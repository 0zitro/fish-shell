// The fish parser. Contains functions for parsing and evaluating code.

use crate::{
    ast::{self, Node},
    builtins::STATUS_ILLEGAL_CMD,
    common::{CancelChecker, PROFILING_ACTIVE},
    complete::CompletionList,
    env::{
        EnvMode, EnvSetMode, EnvStack, EnvStackSetResult, Environment,
        FISH_TERMINAL_COLOR_THEME_VAR, Statuses,
    },
    event::{self, Event},
    expand::{ExpandFlags, expand_string, replace_home_directory_with_tilde},
    fd_ready_set::{FdReadySet, Readiness, Timeout, poll_fd_ready_or_hangup},
    fds::{BEST_O_SEARCH, open_dir},
    flog, flogf, function,
    io::IoChain,
    job_group::MaybeJobId,
    operation_context::{EXPANSION_LIMIT_DEFAULT, OperationContext},
    parse_constants::{
        FISH_MAX_EVAL_DEPTH, FISH_MAX_STACK_DEPTH, ParseError, ParseErrorList, ParseTreeFlags,
        SOURCE_LOCATION_UNKNOWN,
    },
    parse_execution::{EndExecutionReason, EvalOutcome, ExecutionContext},
    parse_tree::{NodeRef, ParsedSourceRef, SourceLineCache, parse_source},
    prelude::*,
    proc::{
        ConcreteAssignment, InternalJobId, Job, JobGroupRef, Pid, ProcStatus,
        SuspensionAvailability, SuspensionForm, SuspensionHandle, SuspensionRecord,
        SuspensionResolution, job_reap, proc_clean_jobs, process_mark_finished_children,
    },
    reader::fish_is_unwinding_for_exit,
    signal::{RawSignal, signal_check_cancel, signal_clear_cancel},
    task::{
        DescriptorTable, Scheduler, StageTask, Task, TaskDescriptors, TaskId, TaskLifecycle,
        TaskTable, WaitCondition, WaitReason,
    },
    task_frame::{EvalFrame, Frame, FrameStack, JobListFrame, StatementFrame},
    topic_monitor,
    wait_handle::{TaskJobCompletion, WaitHandleStore},
    wutil::perror_nix,
};
use assert_matches::assert_matches;
use fish_common::{
    EscapeFlags, EscapeStringStyle, FilenameRef, ScopeGuard, ScopedRefCell, escape_string,
};
use fish_util::get_time;
use fish_widestring::{WExt as _, wcs2bytes};
use libc::c_int;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Write as _;
use std::num::NonZeroU32;
use std::ops::DerefMut;
use std::os::fd::{OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub enum BlockData {
    Function {
        /// Name of the function
        name: WString,
        /// Arguments passed to the function
        args: Vec<WString>,
    },
    Event(Rc<Event>),
    Source {
        /// The sourced file
        file: Arc<WString>,
    },
}

/// block_t represents a block of commands.
#[derive(Clone, Default)]
pub struct Block {
    /// Type of block.
    block_type: BlockType,

    /// [`BlockType`]-specific data.
    ///
    /// None of these data fields are accessed on a regular basis (only for shell introspection), so
    /// we store them in a `Box` to reduce the size of the `Block` itself.
    pub data: Option<Box<BlockData>>,

    /// Pseudo-counter of event blocks
    pub event_blocks: bool,

    /// Name of the file that created this block
    pub src_filename: Option<Arc<WString>>,

    /// The node containing this block, for lazy line number computation.
    src_node: Option<NodeRef<ast::JobPipeline>>,
}

impl Block {
    #[inline(always)]
    pub fn data(&self) -> Option<&BlockData> {
        self.data.as_deref()
    }

    #[inline(always)]
    pub fn wants_pop_env(&self) -> bool {
        self.typ() != BlockType::Top
    }

    /// Return the 1-based line number of this block, using a cache.
    pub fn src_lineno(&self, cache: &mut SourceLineCache) -> Option<NonZeroU32> {
        self.src_node.as_ref()?.lineno_with_cache(cache)
    }
}

impl Block {
    /// Construct from a block type.
    pub fn new(block_type: BlockType) -> Self {
        Self {
            block_type,
            ..Default::default()
        }
    }

    /// Description of the block, for debugging.
    pub fn description(&self) -> WString {
        let mut result = match self.typ() {
            BlockType::WhileBlock => L!("while"),
            BlockType::ForBlock => L!("for"),
            BlockType::IfBlock => L!("if"),
            BlockType::FunctionCall { .. } => L!("function_call"),
            BlockType::SwitchBlock => L!("switch"),
            BlockType::Subst => L!("substitution"),
            BlockType::Top => L!("top"),
            BlockType::Begin => L!("begin"),
            BlockType::Source => L!("source"),
            BlockType::Event => L!("event"),
            BlockType::Breakpoint => L!("breakpoint"),
            BlockType::VariableAssignment => L!("variable_assignment"),
        }
        .to_owned();

        if let Some(src_lineno) = self.src_lineno(&mut SourceLineCache::default()) {
            result.push_utfstr(&sprintf!(" (line %d)", src_lineno.get()));
        }
        if let Some(src_filename) = &self.src_filename {
            result.push_utfstr(&sprintf!(" (file %s)", src_filename));
        }
        result
    }

    pub fn typ(&self) -> BlockType {
        self.block_type
    }

    /// Return if we are a function call (with or without shadowing).
    pub fn is_function_call(&self) -> bool {
        matches!(self.typ(), BlockType::FunctionCall { .. })
    }

    /// Entry points for creating blocks.
    pub fn if_block() -> Block {
        Block::new(BlockType::IfBlock)
    }
    pub fn event_block(event: Event) -> Block {
        let mut b = Block::new(BlockType::Event);
        b.data = Some(Box::new(BlockData::Event(Rc::new(event))));
        b
    }
    pub fn function_block(name: WString, args: Vec<WString>, shadows: bool) -> Block {
        let mut b = Block::new(BlockType::FunctionCall { shadows });
        b.data = Some(Box::new(BlockData::Function { name, args }));
        b
    }
    pub fn source_block(src: FilenameRef) -> Block {
        let mut b = Block::new(BlockType::Source);
        b.data = Some(Box::new(BlockData::Source { file: src }));
        b
    }
    pub fn for_block() -> Block {
        Block::new(BlockType::ForBlock)
    }
    pub fn while_block() -> Block {
        Block::new(BlockType::WhileBlock)
    }
    pub fn switch_block() -> Block {
        Block::new(BlockType::SwitchBlock)
    }
    pub fn scope_block(typ: BlockType) -> Block {
        assert!(
            [BlockType::Begin, BlockType::Top, BlockType::Subst].contains(&typ),
            "Invalid scope type"
        );
        Block::new(typ)
    }
    pub fn breakpoint_block() -> Block {
        Block::new(BlockType::Breakpoint)
    }
    pub fn variable_assignment_block() -> Block {
        Block::new(BlockType::VariableAssignment)
    }
}

type Microseconds = i64;

#[derive(Default)]
pub struct ProfileItem {
    /// Time spent executing the command, including nested blocks.
    pub duration: Microseconds,

    /// The block level of the specified command. Nested blocks and command substitutions both
    /// increase the block level.
    pub level: isize,

    /// If the execution of this command was skipped.
    pub skipped: bool,

    /// The command string.
    pub cmd: WString,
}

impl ProfileItem {
    pub fn new() -> Self {
        Default::default()
    }
    /// Return the current time as a microsecond timestamp since the epoch.
    pub fn now() -> Microseconds {
        get_time()
    }
}

/// Data which is managed in a scoped fashion: is generally set for the duration of a block
/// of code. Note this is stored in a Cell and so must be Copy.
#[derive(Copy, Clone)]
pub struct ScopedData {
    /// The 'depth' of the fish call stack.
    /// -1 means nothing is executing. 0 means we are running a top-level command.
    /// Larger values indicate deeper nesting.
    pub eval_level: isize,

    /// Whether we are running a subshell command.
    pub is_subshell: bool,

    /// Whether we are running an event handler.
    pub is_event: bool,

    /// Whether we are currently interactive.
    pub is_interactive: bool,

    /// Whether the command line is closed for modification from fish script.
    pub readonly_commandline: bool,

    /// Whether to suppress fish_trace output. This occurs in the prompt, event handlers, and key
    /// bindings.
    pub suppress_fish_trace: bool,

    /// The read limit to apply to captured subshell output, or 0 for none.
    pub read_limit: usize,

    /// Whether we are currently cleaning processes.
    pub is_cleaning_procs: bool,

    /// The internal job ID of the job being populated, or 0 if none.
    /// This supports the '--on-job-exit caller' feature.
    pub caller_id: InternalJobId,
}

impl Default for ScopedData {
    fn default() -> Self {
        Self {
            eval_level: -1,
            is_subshell: false,
            is_event: false,
            readonly_commandline: false,
            is_interactive: false,
            suppress_fish_trace: false,
            read_limit: 0,
            is_cleaning_procs: false,
            caller_id: InternalJobId::default(),
        }
    }
}

/// Miscellaneous data.
#[derive(Default)]
pub struct LibraryData {
    /// A fake value to be returned by builtin_commandline. This is used by the completion
    /// machinery when wrapping: e.g. if `tig` wraps `git` then git completions need to see git on
    /// the command line.
    pub transient_commandline: ScopedRefCell<Option<WString>>,

    /// Variables supporting the "status" builtin.
    pub status_vars: StatusVars,

    /// A counter incremented every time a command executes.
    pub exec_count: u64,

    /// A counter incremented every time a command produces a $status.
    pub status_count: u64,

    /// Last reader run count.
    pub last_exec_run_counter: u64,

    /// Number of recursive calls to the internal completion function.
    pub complete_recursion_level: u32,

    /// If set, we are currently within fish's initialization routines.
    pub within_fish_init: bool,

    /// If we're currently repainting the commandline.
    /// Useful to stop infinite loops.
    pub is_repaint: bool,

    /// Whether we called builtin_complete -C without parameter.
    pub builtin_complete_current_commandline: bool,

    /// Whether we should break or continue the current loop.
    /// This is set by the 'break' and 'continue' commands.
    pub loop_status: LoopStatus,

    /// Whether we should return from the current function.
    /// This is set by the 'return' command.
    pub returning: bool,

    /// Whether we should stop executing.
    /// This is set by the 'exit' command, and unset after 'reader_read'.
    /// Note this only exits up to the "current script boundary." That is, a call to exit within a
    /// 'source' or 'read' command will only exit up to that command.
    pub exit_current_script: bool,
}

impl LibraryData {
    pub fn new() -> Self {
        Self {
            last_exec_run_counter: u64::MAX,
            ..Default::default()
        }
    }
}

/// Status variables set by the main thread as jobs are parsed and read by various consumers.
#[derive(Default)]
pub struct StatusVars {
    /// Used to get the head of the current job (not the current command, at least for now)
    /// for `status current-command`.
    pub command: WString,
    /// Used to get the full text of the current job for `status current-commandline`.
    pub commandline: WString,
}

/// The result of Parser::eval family.
#[derive(Default)]
pub struct EvalRes {
    /// The value for $status.
    pub status: ProcStatus,

    /// If set, there was an error that should be considered a failed expansion, such as
    /// command-not-found. For example, `touch (not-a-command)` will not invoke 'touch' because
    /// command-not-found will mark break_expand.
    pub break_expand: bool,

    /// If set, no commands were executed and there we no errors.
    pub was_empty: bool,

    /// If set, no commands produced a $status value.
    pub no_status: bool,
}

impl EvalRes {
    pub fn new(status: ProcStatus) -> Self {
        Self {
            status,
            ..Default::default()
        }
    }
}

/// A newtype for the block index.
/// This is the naive position in the block list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockId(usize);

/// Controls the behavior when fish itself receives a signal and there are
/// no blocks on the stack.
/// The "outermost" parser is responsible for clearing the signal.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum CancelBehavior {
    #[default]
    /// Return the signal to the caller
    Return,
    /// Clear the signal
    Clear,
}

pub struct Parser {
    pub interactive_initialized: bool,

    /// The current filename we are evaluating, either from builtin source or on the command line.
    pub current_filename: ScopedRefCell<Option<FilenameRef>>,

    /// The jobs associated with this parser.
    job_list: Vec<Rc<Job>>,

    /// Our store of recorded wait-handles. These are jobs that finished in the background,
    /// and have been reaped, but may still be wait'ed on.
    wait_handles: WaitHandleStore,

    /// The processes the shell reaps without a job entry, with what happens to each status.
    ///
    /// A disowned job's processes and the process a detachment creates leave the job table; this is
    /// the shell's only record of them, so a status that is not dispatched here is a zombie.
    disowned_processes: BTreeMap<Pid, crate::proc::DisownedOutcome>,

    /// The channel a detached process receives its carried processes' statuses on.
    status_forwarding: Option<crate::proc::StatusForwarding>,

    /// The tasks this process's evaluator drives directly.
    ///
    /// The shell drives its session task; a detached process drives the evaluation it carried across
    /// the detach, which the scheduler must not step: those tasks are the process's own evaluations,
    /// so their `suspend` and `exec` have the process-level meaning.
    evaluation_roots: BTreeSet<TaskId>,

    /// The completed background jobs whose stages are all tasks, in completion order.
    task_job_completions: Vec<TaskJobCompletion>,

    /// The task-only jobs whose status a wait collected while the job entry was still live.
    ///
    /// A wait observes a job that completed during the same scheduler pass, before the cleanup
    /// records its completion; the marker says the status is already collected, so the cleanup
    /// records no completion a later wait would observe a second time.
    collected_job_statuses: BTreeSet<InternalJobId>,

    /// The suspensions whose shell ends are open, for a later `resume`.
    suspensions: BTreeMap<SuspensionHandle, Arc<SuspensionRecord>>,

    /// The number of suspensions in force that name each job.
    ///
    /// A completed stage asks whether its job has a suspension; the count answers that question
    /// without walking the suspension map. A record's job is recorded before the record is added,
    /// so the count follows every record in and out.
    suspensions_of_job: HashMap<InternalJobId, usize>,

    /// The recorded stream a resumed suspension hands to the next stage of its job.
    ///
    /// A shell-evaluated stage reads the recorded descriptor directly, so the stream is not
    /// relayed through the resuming command and the consumer runs while the producer produces.
    stage_handoffs: BTreeMap<(InternalJobId, usize), OwnedFd>,

    /// The tasks this shell records.
    tasks: TaskTable,

    /// The task the evaluator runs.
    current_task: TaskId,

    /// The job whose stage the enclosing task evaluates in place.
    pending_stage_job: Option<InternalJobId>,

    /// The variable assignments of the stage the enclosing task evaluates in place.
    pending_stage_assignments: Vec<ConcreteAssignment>,

    /// The session task, which reads the shell's store.
    session_task: TaskId,

    /// The number of file evaluations the evaluator is inside.
    file_evaluation_depth: u32,

    /// The tasks whose frame stacks a native call holds.
    native_frame_holders: Vec<TaskId>,

    /// The source a stage asked the evaluator to run as its child frame.
    pending_eval: Option<EvalFrame>,

    /// The event handlers the tasks have not evaluated yet, with the task whose frames run each.
    pending_events: Vec<(TaskId, event::EventDispatch)>,

    /// The tasks that can run, in the order they were made runnable.
    scheduler: Scheduler,

    /// Miscellaneous library data.
    pub library_data: LibraryData,

    /// If set, we synchronize universal variables after external commands,
    /// including sending on-variable change events.
    syncs_uvars: bool,

    /// The behavior when fish itself receives a signal and there are no blocks on the stack.
    cancel_behavior: CancelBehavior,

    /// List of profile items.
    profile_items: Vec<ProfileItem>,

    /// Global event blocks.
    pub global_event_blocks: u64,

    // Timeout for blocking terminal queries.
    pub blocking_query_timeout: Option<Duration>,

    // If set, do not print certain error messages to stderr, to keep the tests clean.
    #[cfg(test)]
    pub test_only_suppress_stderr: bool,
}

#[derive(Copy, Clone, Default)]
pub struct ParserEnvSetMode {
    pub mode: EnvMode,
    pub user: bool,
}

/// Return a node reference for `node`, which must be part of `source`'s parsed source.
pub(crate) fn node_ref_of<S: Node, T: Node>(source: &NodeRef<S>, node: &T) -> NodeRef<T> {
    // SAFETY: the caller states that `node` is part of `source`'s parsed source tree, so the
    // reference remains valid for the source's lifetime.
    unsafe { NodeRef::new(source.parsed_source_ref(), node) }
}

impl ParserEnvSetMode {
    pub fn new(mode: EnvMode) -> Self {
        Self { mode, user: false }
    }
    pub fn user(mode: EnvMode) -> Self {
        Self { mode, user: true }
    }
}

impl Parser {
    /// Create a parser.
    pub fn new(variables: EnvStack, cancel_behavior: CancelBehavior) -> Parser {
        let (tasks, session_task) = TaskTable::new(Task::session(variables, None));
        let mut result = Self {
            interactive_initialized: false,
            current_filename: ScopedRefCell::new(None),
            job_list: Default::default(),
            wait_handles: Default::default(),
            disowned_processes: Default::default(),
            status_forwarding: None,
            evaluation_roots: BTreeSet::from([session_task]),
            task_job_completions: Vec::new(),
            collected_job_statuses: BTreeSet::new(),
            suspensions: Default::default(),
            suspensions_of_job: Default::default(),
            stage_handoffs: Default::default(),
            tasks,
            current_task: session_task,
            pending_stage_job: None,
            pending_stage_assignments: Vec::new(),
            session_task,
            file_evaluation_depth: 0,
            native_frame_holders: Vec::new(),
            pending_eval: None,
            pending_events: Vec::new(),
            scheduler: Scheduler::new(),
            library_data: LibraryData::new(),
            syncs_uvars: false,
            cancel_behavior,
            profile_items: Default::default(),
            global_event_blocks: 0,
            blocking_query_timeout: None,
            #[cfg(test)]
            test_only_suppress_stderr: false,
        };

        match open_dir(c".", BEST_O_SEARCH) {
            Ok(fd) => {
                result.task_descriptors_mut().set_cwd_fd(Arc::new(fd));
            }
            Err(err) => {
                perror_nix("Unable to open the current working directory", err);
            }
        }

        result
    }

    /// Adds a job to the beginning of the job list.
    pub fn job_add(&mut self, job: Rc<Job>) {
        assert!(!job.processes().is_empty());
        // The job spec names one job: a completion recorded for an earlier job whose spec this job
        // reuses is no longer addressable through that spec.
        self.task_job_completions
            .retain(|completion| completion.job_id != job.job_id());
        self.jobs_mut().insert(0, job);
    }

    /// Return whether we are currently evaluating a function.
    pub fn is_function(&self) -> bool {
        self.blocks_iter_rev()
            // If a function sources a file, don't descend further.
            .take_while(|b| b.typ() != BlockType::Source)
            .any(|b| b.is_function_call())
    }

    /// Return whether we are currently evaluating a command substitution.
    pub fn is_command_substitution(&self) -> bool {
        self.blocks_iter_rev()
            // If a function sources a file, don't descend further.
            .take_while(|b| b.typ() != BlockType::Source)
            .any(|b| b.typ() == BlockType::Subst)
    }

    /// Evaluate while writing function definitions to the shell's namespace.
    ///
    /// Autoloading is a shell-wide side effect: the definitions it installs are shared by every
    /// task, so the evaluation must not write them into the loading task's frame.
    pub(crate) fn with_shell_functions<T>(&mut self, f: impl FnOnce(&mut Parser) -> T) -> T {
        let saved = std::mem::replace(self.functions_mut(), function::FunctionStore::shell());
        let mut guard = ScopeGuard::new(self, move |parser: &mut Parser| {
            *parser.functions_mut() = saved;
        });
        f(&mut guard)
    }

    /// Add the shell-wide function definitions written since `before` to every task's frame.
    pub(crate) fn install_shell_function_definitions(
        &mut self,
        before: &HashMap<WString, Arc<function::FunctionProperties>>,
    ) {
        let after = function::FunctionStore::shell().definitions_snapshot();
        let changed: Vec<_> = after
            .into_iter()
            .filter(|(name, props)| {
                before
                    .get(name)
                    .is_none_or(|previous| !Arc::ptr_eq(previous, props))
            })
            .collect();
        if !changed.is_empty() {
            self.tasks.add_task_function_definitions(&changed);
        }
    }

    pub fn eval(&mut self, cmd: &wstr, io: &IoChain) -> EvalRes {
        self.eval_with(cmd, io, None, BlockType::Top)
    }

    /// Evaluate the expressions contained in cmd.
    ///
    /// \param cmd the string to evaluate
    /// \param io io redirections to perform on all started jobs
    /// \param job_group if set, the job group to give to spawned jobs.
    /// \param block_type The type of block to push on the block stack, which must be either 'top'
    /// or 'subst'.
    /// Return the result of evaluation.
    pub fn eval_with(
        &mut self,
        cmd: &wstr,
        io: &IoChain,
        job_group: Option<&JobGroupRef>,
        block_type: BlockType,
    ) -> EvalRes {
        // Parse the source into a tree, if we can.
        if let Some(ps) = self.parse_eval_source(cmd) {
            return self.eval_parsed_source(&ps, io, job_group, block_type);
        }

        let break_expand = true;
        EvalRes {
            status: ProcStatus::from_exit_code(STATUS_ILLEGAL_CMD),
            break_expand,
            ..Default::default()
        }
    }

    /// Parse `source` for evaluation, reporting a syntax error as `eval` does.
    ///
    /// Return the parsed source, or `None` after the error has been reported and the status set.
    pub(crate) fn parse_eval_source(&mut self, source: &wstr) -> Option<ParsedSourceRef> {
        let mut error_list = ParseErrorList::new();
        if let Some(ps) = parse_source(
            source.to_owned(),
            ParseTreeFlags::default(),
            Some(&mut error_list),
        ) {
            return Some(ps);
        }

        // Get a backtrace. This includes the message.
        let backtrace_and_desc = self.get_backtrace(source, &error_list);

        if !self.test_only_suppress_stderr() {
            // Print it.
            eprintf!("%s\n", backtrace_and_desc);
        }

        // Set a valid status.
        self.set_last_statuses(Statuses::just(STATUS_ILLEGAL_CMD));
        None
    }

    /// Parse `source` for a file evaluation.
    ///
    /// Return the parsed source, or the error text `eval_file_wstr` reports.
    pub(crate) fn parse_file_source(&mut self, source: &wstr) -> Result<ParsedSourceRef, WString> {
        use crate::parse_tree::ParsedSource;
        use crate::parse_util::detect_parse_errors_in_ast;
        let mut errors = vec![];
        let ast = ast::parse(source, ParseTreeFlags::default(), Some(&mut errors));
        let mut errored = ast.errored();
        if !errored {
            errored = detect_parse_errors_in_ast(&ast, source, Some(&mut errors)).is_err();
        }
        if errored {
            let sb = self.get_backtrace(source, &errors);
            return Err(sb);
        }

        // Construct a parsed source ref.
        // Be careful to transfer ownership, this could be a very large string.
        Ok(Arc::new(ParsedSource::new(source.to_owned(), ast)))
    }

    /// Evaluate the parsed source ps.
    /// Because the source has been parsed, a syntax error is impossible.
    pub fn eval_parsed_source(
        &mut self,
        ps: &ParsedSourceRef,
        io: &IoChain,
        job_group: Option<&JobGroupRef>,
        block_type: BlockType,
    ) -> EvalRes {
        assert_matches!(block_type, BlockType::Top | BlockType::Subst);
        let job_list = ps.top_job_list();
        if !job_list.is_empty() {
            // Execute the top job list.
            self.eval_node(&job_list, io, job_group, block_type)
        } else {
            let status = ProcStatus::from_exit_code(self.last_status());
            EvalRes {
                status,
                break_expand: false,
                was_empty: true,
                no_status: true,
            }
        }
    }

    pub fn eval_wstr(
        &mut self,
        src: WString,
        io: &IoChain,
        job_group: Option<&JobGroupRef>,
        block_type: BlockType,
    ) -> Result<EvalRes, WString> {
        let ps = self.parse_file_source(&src)?;
        Ok(self.eval_parsed_source(&ps, io, job_group, block_type))
    }

    /// Record that a file evaluation started.
    pub(crate) fn enter_file_evaluation(&mut self) {
        self.file_evaluation_depth += 1;
    }

    /// Record that a file evaluation completed.
    pub(crate) fn leave_file_evaluation(&mut self) {
        self.file_evaluation_depth -= 1;
    }

    pub fn eval_file_wstr(
        &mut self,
        src: WString,
        filename: Arc<WString>,
        io: &IoChain,
        job_group: Option<&JobGroupRef>,
    ) -> Result<EvalRes, WString> {
        let _interactive_push = self.push_scope(|s| s.is_interactive = false);
        let sb = self.push_block(Block::source_block(filename.clone()));
        let _filename_push = self.current_filename.scoped_replace(Some(filename));

        self.enter_file_evaluation();
        let ret = self.eval_wstr(src, io, job_group, BlockType::Top);
        self.leave_file_evaluation();

        self.pop_block(sb);
        self.libdata_mut().exit_current_script = false;
        ret
    }

    /// Queue the source a stage runs as the evaluator's child frame.
    pub(crate) fn queue_eval(&mut self, frame: EvalFrame) {
        let previous = self.pending_eval.replace(frame);
        assert!(previous.is_none(), "one eval source is queued at a time");
    }

    /// Take the source a stage queued for the evaluator.
    pub(crate) fn take_pending_eval(&mut self) -> Option<EvalFrame> {
        self.pending_eval.take()
    }

    /// Record that the task `task` evaluates the handler `dispatch` names before its next frame step.
    pub(crate) fn queue_event(&mut self, task: TaskId, dispatch: event::EventDispatch) {
        self.pending_events.push((task, dispatch));
    }

    /// Take the first event the task `task` has not evaluated yet.
    pub(crate) fn take_pending_event(&mut self, task: TaskId) -> Option<event::EventDispatch> {
        let index = self
            .pending_events
            .iter()
            .position(|(target, _)| *target == task)?;
        Some(self.pending_events.remove(index).1)
    }

    /// Return whether the task `task` has an event to evaluate.
    pub(crate) fn has_pending_event(&self, task: TaskId) -> bool {
        self.pending_events
            .iter()
            .any(|(target, _)| *target == task)
    }

    /// Drop the events the task `task` will never evaluate, returning them.
    pub(crate) fn forget_pending_events(&mut self, task: TaskId) -> Vec<event::EventDispatch> {
        let mut dropped = Vec::new();
        let mut kept = Vec::with_capacity(self.pending_events.len());
        for (target, dispatch) in self.pending_events.drain(..) {
            if target == task {
                dropped.push(dispatch);
            } else {
                kept.push((target, dispatch));
            }
        }
        self.pending_events = kept;
        dropped
    }

    /// Make the task `task` runnable so it can evaluate a queued event.
    ///
    /// The task evaluates the handler as a nested evaluation and records the wait it had again when
    /// the handler completes, so the wait need not be satisfied for the handler to run.
    pub(crate) fn wake_task_for_event(&mut self, task: TaskId) {
        if self.scheduler.reason(task).is_none() {
            return;
        }
        if !self
            .task_mut(task)
            .is_some_and(|task| task.transition_lifecycle_to(TaskLifecycle::Runnable))
        {
            return;
        }
        self.scheduler.wake(task);
    }

    /// Return whether the task `task` can evaluate an event in its frames.
    pub(crate) fn task_accepts_event(&self, task: TaskId) -> bool {
        self.task_lifecycle_of(task)
            .is_some_and(|lifecycle| lifecycle != TaskLifecycle::Finished)
    }

    /// Return the session task's identity.
    pub(crate) fn session_task_id(&self) -> TaskId {
        self.session_task
    }

    /// Evaluates a node.
    /// The node type must be ast::Statement or ast::JobList.
    pub fn eval_node<T: Node>(
        &mut self,
        node: &NodeRef<T>,
        block_io: &IoChain,
        job_group: Option<&JobGroupRef>,
        block_type: BlockType,
    ) -> EvalRes {
        // This native call holds the evaluation's frames; a task suspension cannot resume through
        // them, so `suspend` refuses a suspension of the task whose frames are held here.
        self.native_frame_holders.push(self.current_task_id());
        let result = self.eval_node_inner(node, block_io, job_group, block_type);
        self.native_frame_holders.pop();
        result
    }

    /// Return whether a native call holds the current task's frame stack.
    pub(crate) fn current_task_frames_held_natively(&self) -> bool {
        self.native_frame_holders.contains(&self.current_task_id())
    }

    fn eval_node_inner<T: Node>(
        &mut self,
        node: &NodeRef<T>,
        block_io: &IoChain,
        job_group: Option<&JobGroupRef>,
        block_type: BlockType,
    ) -> EvalRes {
        // Only certain blocks are allowed.
        assert_matches!(
            block_type,
            BlockType::Top | BlockType::Subst,
            "Invalid block type"
        );

        // If fish itself got a cancel signal, then we want to unwind back to the parser which
        // has a Clear cancellation behavior.
        // Note this only happens in interactive sessions. In non-interactive sessions, SIGINT will
        // cause fish to exit.
        let sig = signal_check_cancel();
        if sig != 0 {
            if self.cancel_behavior == CancelBehavior::Clear
                && self.current_task().blocks().is_empty()
            {
                signal_clear_cancel();
            } else {
                return EvalRes::new(ProcStatus::from_signal(RawSignal::new(sig)));
            }
        }

        // A helper to detect if we got a signal.
        // This includes both signals sent to fish (user hit control-C while fish is foreground) and
        // signals from the job group (e.g. some external job terminated with SIGQUIT).
        let jg = job_group.cloned();
        let check_cancel_signal = move || {
            // Did fish itself get a signal?
            let sig = signal_check_cancel();
            if sig != 0 {
                return Some(RawSignal::new(sig));
            }
            // Has this job group been cancelled?
            jg.as_ref().and_then(|jg| jg.get_cancel_signal())
        };

        // If we have a job group which is cancelled, then do nothing.
        if let Some(sig) = check_cancel_signal() {
            return EvalRes::new(ProcStatus::from_signal(sig));
        }

        job_reap(self, false, Some(block_io)); // not sure why we reap jobs here

        // Start it up
        let scope_block = self.push_block(Block::scope_block(block_type));
        let block_count_at_entry = self.blocks_size();
        let scoped_data_at_entry = self.scope();

        // Restore the current pipeline node.
        let restore_current_node = self.current_node().scoped_replace(None);

        // Move the task's frame stack out for the evaluator.
        let mut frames = self.take_frame_stack();
        let initial_frame = {
            use ast::Kind::{JobList, Statement};
            match node.kind() {
                Statement(statement) => Frame::Statement(StatementFrame {
                    statement: node_ref_of(node, statement),
                    associated_block: Some(scope_block),
                    started: false,
                    header_expansion: None,
                }),
                JobList(jobs) => Frame::JobList(JobListFrame {
                    jobs: node_ref_of(node, jobs),
                    next_conjunction: 0,
                    associated_block: Some(scope_block),
                    checked: false,
                    result: EndExecutionReason::Ok,
                }),
                _ => unreachable!(),
            }
        };

        // Create a new execution context.
        let mut execution_ctx = ExecutionContext::new(node.parsed_source_ref(), block_io.clone());
        execution_ctx.job_group = job_group.cloned();

        // A nested evaluation writes through its own descriptors and job group. The task's active
        // context is that evaluation's for its duration and its own again afterwards; the call holds
        // the task's frames, so a suspension cannot be retained through it.
        let saved_task_context = self.current_task_evaluation_context();
        self.set_current_task_evaluation_context(block_io.clone(), job_group.cloned());

        // Check the exec count so we know if anything got executed.
        let (prev_exec_count, prev_status_count) = {
            let ld = self.libdata();
            (ld.exec_count, ld.status_count)
        };

        let mut pending_initial = Some(initial_frame);
        let job_group_for_cancel = job_group.cloned();
        let mut abandoned = false;
        let reason = loop {
            if signal_check_cancel() != 0 || fish_is_unwinding_for_exit() {
                abandoned = true;
                break EndExecutionReason::Error;
            }
            let mut op_ctx = self.context();
            op_ctx.job_group = job_group.cloned();
            let jg = job_group_for_cancel.clone();
            let cancel_checker: CancelChecker = Box::new(move || {
                signal_check_cancel() != 0
                    || jg
                        .as_ref()
                        .and_then(|group| group.get_cancel_signal())
                        .is_some()
            });
            op_ctx.cancel_checker = cancel_checker;

            let outcome = match pending_initial.take() {
                Some(initial) => execution_ctx.evaluate_frames(&mut op_ctx, &mut frames, initial),
                None => execution_ctx.evaluate_frame_stack(&mut op_ctx, &mut frames),
            };
            match outcome {
                EvalOutcome::Completed(reason) => break reason,
                EvalOutcome::Suspended => {
                    // A task suspends only through its own frame stack, which this native call does
                    // not hold; `suspend` refuses a suspension inside a nested evaluation.
                    unreachable!("a nested evaluation does not suspend its task");
                }
                EvalOutcome::Stopped => {
                    // A cursor evaluation is stepped by the scheduler for the task it peeks, not by
                    // a nested native evaluation.
                    unreachable!("a nested evaluation does not stop at a cursor");
                }
                EvalOutcome::Blocked(reason) => {
                    let current = self.current_task_id();
                    self.register_blocked(current, reason);
                    self.run_scheduler_until(current);
                }
            }
        };
        let (new_exec_count, new_status_count) = {
            let ld = self.libdata();
            (ld.exec_count, ld.status_count)
        };
        if abandoned {
            // A cancelled evaluation discards its frames without running their completion steps, so
            // the state those frames pushed is restored from the entry record.
            let cancel_signal = signal_check_cancel();
            while let Some(frame) = frames.pop() {
                match frame {
                    Frame::Stage(mut stage_frame) if cancel_signal != 0 => {
                        crate::parse_execution::abandon_stage_frame(
                            self,
                            stage_frame.as_mut(),
                            RawSignal::new(cancel_signal),
                        );
                    }
                    Frame::Job(mut job_frame) => {
                        crate::parse_execution::finish_abandoned_job_frame(
                            self,
                            job_frame.as_mut(),
                        );
                    }
                    _ => {}
                }
            }
            debug_assert!(frames.pop().is_none());
            self.set_scope(scoped_data_at_entry);
            while self.blocks_size() > block_count_at_entry {
                let outermost_block = BlockId(self.blocks_size() - 1);
                self.pop_block(outermost_block);
            }
            self.scheduler.forget(self.current_task_id());
            let libdata = self.libdata_mut();
            libdata.returning = false;
            libdata.loop_status = LoopStatus::Normals;
        }
        self.restore_frame_stack(frames);
        self.set_current_task_evaluation_context(saved_task_context.0, saved_task_context.1);

        drop(restore_current_node);
        self.pop_block(scope_block);

        job_reap(self, false, Some(block_io)); // reap again

        let sig = signal_check_cancel();
        if sig != 0 {
            EvalRes::new(ProcStatus::from_signal(RawSignal::new(sig)))
        } else if let Some(sig) = execution_ctx.cancel_signal() {
            EvalRes::new(ProcStatus::from_signal(sig))
        } else {
            let status = ProcStatus::from_exit_code(self.last_status());
            let break_expand = reason == EndExecutionReason::Error;
            EvalRes {
                status,
                break_expand,
                was_empty: !break_expand && prev_exec_count == new_exec_count,
                no_status: prev_status_count == new_status_count,
            }
        }
    }

    /// Evaluate line as a list of parameters, i.e. tokenize it and perform parameter expansion and
    /// cmdsubst execution on the tokens. Errors are ignored. If a parser is provided, it is used
    /// for command substitution expansion.
    pub fn expand_argument_list(
        arg_list_src: &wstr,
        flags: ExpandFlags,
        ctx: &mut OperationContext<'_>,
    ) -> CompletionList {
        // Parse the string as an argument list.
        let ast = ast::parse_argument_list(arg_list_src, ParseTreeFlags::default(), None);
        if ast.errored() {
            // Failed to parse. Here we expect to have reported any errors in test_args.
            return vec![];
        }

        // Get the root argument list and extract arguments from it.
        let mut result = vec![];
        for arg in &ast.top().arguments {
            let arg_src = arg.source(arg_list_src);
            if expand_string(arg_src.to_owned(), &mut result, flags, ctx, None).failed() {
                break; // failed to expand a string
            }
        }
        result
    }

    /// Returns a string describing the current parser position in the format 'FILENAME (line
    /// LINE_NUMBER): LINE'. Example:
    ///
    /// init.fish (line 127): ls|grep pancake
    pub fn current_line(&self) -> WString {
        let lineno = self.lineno_for_display();
        let file = self.current_filename();

        let mut prefix = WString::new();

        // If we are not going to print a stack trace, at least print the line number and filename.
        if !self.is_interactive() || self.is_function() {
            if let Some(file) = file {
                prefix.push_utfstr(&wgettext_fmt!(
                    "%s (line %d)",
                    &user_presentable_path(&file, self.vars()),
                    lineno
                ));
            } else if self.libdata().within_fish_init {
                prefix.push_utfstr(&wgettext_fmt!("Startup (line %d)", lineno));
            } else {
                prefix.push_utfstr(&wgettext_fmt!("Standard input (line %d)", lineno));
            }
        }

        let skip_caret = self.is_interactive() && !self.is_function();

        // Use an error with empty text.
        let mut line_info = {
            let node_ref = self.current_node().borrow();
            let Some(node_ref) = node_ref.as_ref() else {
                return WString::new();
            };
            let Some(source_offset) = node_ref.source_offset() else {
                return WString::new();
            };
            let empty_error = ParseError {
                source_start: source_offset,
                ..Default::default()
            };

            empty_error.describe_with_prefix(
                node_ref.source_str(),
                &prefix,
                self.is_interactive(),
                skip_caret,
            )
        };
        if !line_info.is_empty() {
            line_info.push('\n');
        }

        line_info.push_utfstr(&self.stack_trace());
        line_info
    }

    /// Returns the current line number, indexed from 1.
    pub fn lineno(&self) -> Option<NonZeroU32> {
        self.current_node()
            .borrow()
            .as_ref()
            .and_then(|n| n.lineno())
    }

    /// Returns the current line number, indexed from 1, or zero if not sourced.
    pub fn lineno_for_display(&self) -> u32 {
        self.lineno().map_or(0, |n| n.get())
    }

    /// Returns a NodeRef to the current node being executed, if any.
    /// This can be used for lazy line number computation.
    pub fn current_node(&self) -> &ScopedRefCell<Option<NodeRef<ast::JobPipeline>>> {
        self.current_task().current_node()
    }

    /// Return whether we are currently evaluating a "block" such as an if statement.
    /// This supports 'status is-block'.
    pub fn is_block(&self) -> bool {
        // Note historically this has descended into 'source', unlike 'is_function'.
        self.blocks_iter_rev().any(|b| {
            ![
                BlockType::Top,
                BlockType::Subst,
                BlockType::VariableAssignment,
            ]
            .contains(&b.typ())
        })
    }

    /// Return whether we have a breakpoint block.
    pub fn is_breakpoint(&self) -> bool {
        self.blocks_iter_rev()
            .any(|b| b.typ() == BlockType::Breakpoint)
    }

    // Return an iterator over the blocks, in reverse order.
    // That is, the first block is the innermost block.
    pub fn blocks_iter_rev<'a>(&'a self) -> impl Iterator<Item = &'a Block> {
        self.current_task().blocks().iter().rev()
    }

    // Return the block at a given index, where 0 is the innermost block.
    pub fn block_at_index(&self, index: usize) -> Option<&Block> {
        let block_list = self.current_task().blocks();
        let block_count = block_list.len();
        if index >= block_count {
            None
        } else {
            Some(&block_list[block_count - 1 - index])
        }
    }

    // Return the block at a given index, where 0 is the innermost block.
    pub fn block_at_index_mut(&mut self, index: usize) -> Option<&mut Block> {
        let block_list = self.current_task_mut().blocks_mut();
        let block_count = block_list.len();
        if index >= block_count {
            None
        } else {
            Some(&mut block_list[block_count - 1 - index])
        }
    }

    // Return the block with the given id, asserting it exists. Note ids are recycled.
    pub fn block_with_id(&self, id: BlockId) -> &Block {
        &self.current_task().blocks()[id.0]
    }

    pub fn blocks_size(&self) -> usize {
        self.current_task().blocks().len()
    }

    /// Get the list of jobs.
    pub fn jobs(&self) -> &[Rc<Job>] {
        &self.job_list
    }

    pub fn jobs_mut(&mut self) -> &mut Vec<Rc<Job>> {
        &mut self.job_list
    }

    /// Record a suspension for a later `resume`, returning the handle that denotes it.
    pub fn add_suspension(&mut self, suspension: Arc<SuspensionRecord>) -> SuspensionHandle {
        let handle = SuspensionHandle::allocate();
        if let Some(job) = suspension.job() {
            *self.suspensions_of_job.entry(job).or_default() += 1;
        }
        self.suspensions.insert(handle, suspension);
        handle
    }

    /// Record that the next stage `stage` of `job` reads `stdin` directly.
    pub(crate) fn record_stage_handoff(
        &mut self,
        job: InternalJobId,
        stage: usize,
        stdin: OwnedFd,
    ) {
        self.stage_handoffs.insert((job, stage), stdin);
    }

    /// Take the recorded stream the stage `stage` of `job` reads instead of its pipeline input.
    pub(crate) fn take_stage_handoff(
        &mut self,
        job: InternalJobId,
        stage: usize,
    ) -> Option<OwnedFd> {
        self.stage_handoffs.remove(&(job, stage))
    }

    /// Return what `handle` denotes, without consuming the suspension.
    pub fn find_suspension(&self, handle: SuspensionHandle) -> SuspensionResolution {
        let Some(record) = self.suspensions.get(&handle) else {
            return SuspensionResolution::Unknown;
        };
        if record.identity_task().is_some() {
            return if record.continuation_consumed() {
                SuspensionResolution::Consumed
            } else {
                SuspensionResolution::Available(Arc::clone(record))
            };
        }
        match record.availability() {
            SuspensionAvailability::Available => {
                SuspensionResolution::Available(Arc::clone(record))
            }
            SuspensionAvailability::Consumed => SuspensionResolution::Consumed,
        }
    }

    /// Consume the suspension that `handle` denotes.
    pub fn consume_suspension(&mut self, handle: SuspensionHandle) -> SuspensionResolution {
        match self.find_suspension(handle) {
            SuspensionResolution::Available(record) => {
                let available = if record.identity_task().is_some() {
                    record.consume_state()
                } else {
                    record.consume()
                };
                if available {
                    SuspensionResolution::Available(record)
                } else {
                    SuspensionResolution::Consumed
                }
            }
            resolution => resolution,
        }
    }

    /// Return the job entry a suspension names, whether or not the entry still has a live stage.
    pub(crate) fn job_of_suspension(&self, record: &SuspensionRecord) -> Option<Rc<Job>> {
        record.job().and_then(|job| self.job_with_internal_id(job))
    }

    /// Return the job a suspension names while a stage of it is live.
    ///
    /// A process-directed verb needs a target; a suspension whose job entry has no live task or
    /// process still resolves for its descriptors but has no process to act on.
    pub(crate) fn live_job_of_suspension(&self, record: &SuspensionRecord) -> Option<Rc<Job>> {
        self.job_of_suspension(record)
            .filter(|job| self.job_has_live_stage(job))
    }

    /// Return whether a stage of `job` is live: a task stage whose task has not finished, or a
    /// process that has not completed.
    pub(crate) fn job_has_live_stage(&self, job: &Job) -> bool {
        job.processes()
            .iter()
            .any(|process| match process.task_id.get() {
                Some(task_id) => self
                    .task_lifecycle_of(*task_id)
                    .is_some_and(|lifecycle| lifecycle != TaskLifecycle::Finished),
                None => !process.is_completed(),
            })
    }

    /// Remove the suspension `handle` denotes and return it.
    pub(crate) fn forget_suspension(
        &mut self,
        handle: SuspensionHandle,
    ) -> Option<Arc<SuspensionRecord>> {
        let record = self.suspensions.remove(&handle)?;
        if let Some(job) = record.job() {
            let count = self
                .suspensions_of_job
                .get_mut(&job)
                .expect("a suspension counted its job");
            *count -= 1;
            if *count == 0 {
                self.suspensions_of_job.remove(&job);
            }
        }
        Some(record)
    }

    /// Remove every suspension that names the job `job`.
    pub(crate) fn forget_job_suspensions(&mut self, job: InternalJobId) {
        self.suspensions
            .retain(|_, record| record.job() != Some(job));
        self.suspensions_of_job.remove(&job);
    }

    /// Record that the current task suspends its evaluation once its current stage completes.
    pub(crate) fn request_task_suspension(&mut self, suspension: Arc<SuspensionRecord>) {
        self.current_task_mut().request_suspension(suspension);
    }

    /// Return whether the current task requested a suspension.
    pub(crate) fn current_task_requested_suspension(&self) -> bool {
        self.current_task().has_suspension_request()
    }

    /// Suspend the task `id`, retaining `frames` as the evaluation state `suspension` continues.
    pub(crate) fn suspend_task(
        &mut self,
        id: TaskId,
        suspension: &SuspensionRecord,
        frames: FrameStack,
    ) {
        if let Some(task) = self.task_mut(id) {
            *task.frames_mut() = frames;
            let _ = task.transition_lifecycle_to(TaskLifecycle::Suspended);
        }
        suspension.record_continuation(id);
    }

    /// Make the task `continuation` names runnable and lend it the segment's destinations.
    ///
    /// `segment_chain` supplies the destinations the resumed segment writes through: a descriptor is
    /// lent through the task's descriptor table, an in-memory destination through the task's
    /// evaluation context, so its element separation survives. Standard input is left out, which a
    /// resume does not replace. Return the task's identity and the job whose stage it evaluates.
    pub(crate) fn start_resumed_task(
        &mut self,
        continuation: TaskId,
        segment_chain: &IoChain,
    ) -> Option<(TaskId, Option<InternalJobId>)> {
        let task_id = continuation;
        let job_id = {
            let same_job = self
                .task(task_id)
                .and_then(Task::stage)
                .map(|stage| stage.job)
                == self.current_job();
            let task = self.task_mut(task_id)?;
            let mut segment = IoChain::new();
            for io in &segment_chain.0 {
                if io.fd() != libc::STDIN_FILENO {
                    segment.push(Arc::clone(io));
                }
            }
            task.descriptors_mut().lend_segment(&segment);
            if !same_job {
                task.lend_segment_context(&segment);
            }
            let _ = task.transition_lifecycle_to(TaskLifecycle::Runnable);
            task.stage().map(|stage| stage.job)
        };
        self.schedule_runnable_task(task_id);
        Some((task_id, job_id))
    }

    /// Make the task `id` runnable with `frame` above its retained frames.
    ///
    /// `resume --eval` uses this: the retained continuation is not taken, so `suspension` remains
    /// available while the source evaluates, and the task stops with its frames when the source
    /// ends. The source runs with the task's own descriptor chain, not the resuming command's.
    pub(crate) fn start_cursor_eval(
        &mut self,
        id: TaskId,
        frame: Frame,
        suspension: Arc<SuspensionRecord>,
    ) -> bool {
        let Some(task) = self.task_mut(id) else {
            return false;
        };
        task.frames_mut().push(frame);
        task.set_cursor_eval(suspension);
        let _ = task.transition_lifecycle_to(TaskLifecycle::Runnable);
        self.schedule_runnable_task(id);
        true
    }

    /// Copy the continuation a suspension retains, giving the copy its own handle and continuation.
    ///
    /// The copy shares the suspension's affine payload, the task store, the function namespace and
    /// the job table with the original; the original record is not taken, so both handles resume
    /// independently.
    pub(crate) fn copy_continuation(
        &mut self,
        suspension: &Arc<SuspensionRecord>,
    ) -> Option<SuspensionHandle> {
        let continuation = suspension.continuation_task()?;
        let task = self.task(continuation)?.copy_for_continuation();
        let copy_id = self.tasks.insert(task);
        let record = Arc::new(suspension.copy_for_continuation());
        record.record_continuation(copy_id);
        record.record_identity_task(copy_id);
        let handle = self.add_suspension(Arc::clone(&record));
        self.task_mut(copy_id)?.set_identity(handle, record);
        Some(handle)
    }

    /// Replace the handle that names the current state of task `id`.
    fn replace_task_identity(
        &mut self,
        id: TaskId,
        record: Arc<SuspensionRecord>,
    ) -> Option<SuspensionHandle> {
        let previous = self.task_mut(id)?.take_identity();
        record.record_identity_task(id);
        let handle = self.add_suspension(Arc::clone(&record));
        self.task_mut(id)?.set_identity(handle, record);
        if let Some((_, old)) = previous {
            old.consume_state();
        }
        Some(handle)
    }

    /// Move the current task to a new state, returning the handle and record that name it.
    pub(crate) fn transition_current_task_state(
        &mut self,
    ) -> Option<(SuspensionHandle, Arc<SuspensionRecord>)> {
        let id = self.current_task_id();
        let previous = self.task_identity_record(id)?;
        let record = Arc::new(previous.successor_for_state());
        let handle = self.replace_task_identity(id, Arc::clone(&record))?;
        Some((handle, record))
    }

    /// Move task `id` to a new state, returning the handle that names it.
    pub(crate) fn advance_task_state(
        &mut self,
        id: TaskId,
        previous: &SuspensionRecord,
    ) -> Option<SuspensionHandle> {
        let record = Arc::new(previous.successor_for_state());
        self.replace_task_identity(id, record)
    }

    /// Record the words a resume delivers to the task `id`'s suspended stage.
    pub(crate) fn set_task_delivered_values(&mut self, id: TaskId, values: Vec<WString>) {
        self.task_mut(id)
            .expect("the resumed task is recorded")
            .set_delivered_values(values);
    }

    /// Take the words a resume delivered to the current task's suspended stage.
    pub(crate) fn take_delivered_values(&mut self) -> Option<Vec<WString>> {
        self.current_task_mut().take_delivered_values()
    }

    /// Return the status of the point at which the task `id` is stopped.
    pub(crate) fn task_point_status(&self, id: TaskId) -> Option<c_int> {
        self.task(id)
            .map(|task| task.store().variables().last_status())
    }

    /// Return the status the stage task `task_id` of `job` recorded when it finished.
    pub(crate) fn task_stage_status(&self, job: InternalJobId, task_id: TaskId) -> Option<c_int> {
        let job = self.job_with_internal_id(job)?;
        let process = job
            .processes()
            .iter()
            .find(|process| process.task_id.get() == Some(&task_id))?;
        Some(process.status().status_value())
    }

    /// Wait for an event that may continue a blocked task; return whether a task was blocked.
    pub(crate) fn wait_for_task_event(&mut self) -> bool {
        self.wait_for_events(None)
    }

    /// Return the identities of the task stages of `job`.
    fn job_task_ids(&self, job: &Job) -> Vec<TaskId> {
        job.processes()
            .iter()
            .filter_map(|process| process.task_id.get().copied())
            .collect()
    }

    /// Return the handle that names the task `id`'s current state.
    pub(crate) fn task_identity_handle(&self, id: TaskId) -> Option<SuspensionHandle> {
        self.task(id).and_then(Task::identity_handle)
    }

    /// Return the record the task `id`'s handle denotes.
    pub(crate) fn task_identity_record(&self, id: TaskId) -> Option<Arc<SuspensionRecord>> {
        self.task(id)
            .and_then(Task::identity_record)
            .map(Arc::clone)
    }

    /// Return the task-form suspension that retains the evaluation state of the task `id`.
    fn suspension_of_task(&self, id: TaskId) -> Option<Arc<SuspensionRecord>> {
        self.task_identity_record(id).or_else(|| {
            self.suspensions
                .values()
                .find(|record| record.continuation_task() == Some(id))
                .cloned()
        })
    }

    /// Remove every suspension that names or retains the evaluation state of the task `id`.
    fn forget_task_suspensions(&mut self, id: TaskId) {
        let handles: Vec<SuspensionHandle> = self
            .suspensions
            .iter()
            .filter(|(_, record)| {
                record.continuation_task() == Some(id) || record.identity_task() == Some(id)
            })
            .map(|(handle, _)| *handle)
            .collect();
        for handle in handles {
            self.forget_suspension(handle);
        }
    }

    /// Return whether a suspension retains the evaluation state of the task `id`.
    pub(crate) fn task_is_suspended(&self, id: TaskId) -> bool {
        self.task(id)
            .is_some_and(|task| task.lifecycle() == TaskLifecycle::Suspended)
    }

    /// Return whether the task `id` is stopped because its terminal read waits for the foreground.
    pub(crate) fn task_is_terminal_read_stopped(&self, id: TaskId) -> bool {
        self.task(id)
            .is_some_and(|task| task.lifecycle() == TaskLifecycle::Blocked)
            && self.scheduler.reason(id).is_some_and(|reason| {
                reason
                    .conditions()
                    .iter()
                    .any(|condition| matches!(condition, WaitCondition::TerminalRead(_)))
            })
    }

    /// Suspend a running or blocked task of `job` and retain its evaluation state.
    ///
    /// The suspension is recorded with the job link so `fg`, `bg` and `disown` find it, and no
    /// handle is written: a stop signal names its job rather than a suspension. A task already
    /// stopped by its terminal read is stopped and is left as it is.
    pub(crate) fn suspend_job_tasks(&mut self, job: &Job) {
        for task_id in self.job_task_ids(job) {
            let Some(task) = self.task(task_id) else {
                continue;
            };
            if task.lifecycle() != TaskLifecycle::Blocked
                || self.task_is_terminal_read_stopped(task_id)
            {
                continue;
            }
            let record = match self.task_identity_record(task_id) {
                Some(record) => record,
                None => {
                    let record = Arc::new(SuspensionRecord::new(SuspensionForm::Task));
                    record.record_identity_task(task_id);
                    record.record_job(job.internal_job_id);
                    let handle = self.add_suspension(Arc::clone(&record));
                    self.task_mut(task_id)
                        .expect("the task is present")
                        .set_identity(handle, Arc::clone(&record));
                    record
                }
            };
            self.scheduler.forget(task_id);
            let frames = self
                .take_task_frames(task_id)
                .expect("a blocked task records its frames");
            self.suspend_task(task_id, &record, frames);
        }
    }

    /// Make every suspended task of `job` runnable and return its continuation statuses.
    ///
    /// A task stopped by its terminal read is woken to read again; the job is still not foreground,
    /// so it stops again, which is what continuing the job means.
    pub(crate) fn resume_job_tasks(&mut self, job: &Job) {
        for task_id in self.job_task_ids(job) {
            let terminal_read_stopped = self.task_is_terminal_read_stopped(task_id);
            if !self.task_is_suspended(task_id) && !terminal_read_stopped {
                continue;
            }
            if !terminal_read_stopped {
                let Some(record) = self.suspension_of_task(task_id) else {
                    continue;
                };
                if record.take_continuation().is_none() {
                    continue;
                }
                self.advance_task_state(task_id, &record);
            }
            self.scheduler.forget(task_id);
            if let Some(task) = self.task_mut(task_id) {
                let _ = task.transition_lifecycle_to(TaskLifecycle::Runnable);
            }
            self.schedule_runnable_task(task_id);
        }
    }

    /// Discard the evaluation state of the tasks `tasks`, leaving the processes they started.
    pub(crate) fn discard_evaluation_closure(&mut self, tasks: &BTreeSet<TaskId>) {
        for &task_id in tasks {
            if self.task(task_id).is_some() {
                self.discard_task_evaluation(task_id, None, false);
            }
        }
    }

    /// Drop every task whose identity `keep` does not accept.
    pub(crate) fn retain_tasks(&mut self, keep: &BTreeSet<TaskId>) -> Vec<TaskId> {
        let ids: Vec<TaskId> = self.tasks.ids().collect();
        let mut dropped = Vec::new();
        for id in ids {
            if keep.contains(&id) {
                continue;
            }
            let _ = self.remove_task(id);
            dropped.push(id);
        }
        dropped
    }

    /// Clear the records that name another process's workloads, keeping the evaluation's own state.
    ///
    /// A detached process starts with empty job-control namespaces: the shell's wait handles,
    /// suspensions, task identities, completion records and disowned processes are not observable in
    /// it, and its own are not observable in the shell.
    pub(crate) fn reset_process_namespaces(&mut self) {
        self.wait_handles.clear();
        self.task_job_completions.clear();
        self.collected_job_statuses.clear();
        self.suspensions.clear();
        self.suspensions_of_job.clear();
        self.stage_handoffs.clear();
        self.disowned_processes.clear();
        event::clear_blocked_events();
        let ids: Vec<TaskId> = self.tasks.ids().collect();
        for id in ids {
            if let Some(task) = self.task_mut(id) {
                let _ = task.take_identity();
            }
        }
    }

    /// Terminate every task of `job` with `signal`, recording the signal as its stage's status.
    ///
    /// The processes the evaluation started are signalled and left for the ordinary reaper: the
    /// evaluation's closure has no owner left to wait for them, so removing their entries here
    /// would orphan them.
    pub(crate) fn terminate_job_tasks(&mut self, job: &Job, signal: RawSignal) {
        for task_id in self.job_task_ids(job) {
            self.discard_task_evaluation(task_id, Some(signal), true);
            if let Some(process) = job
                .processes()
                .iter()
                .find(|process| process.task_id.get() == Some(&task_id))
                && process.pid().is_none()
            {
                process.status.set(ProcStatus::from_signal(signal));
                process.completed.store(true);
            }
        }
    }

    /// Discard the evaluation state of the task `id` and the job entries it started.
    fn discard_task_evaluation(
        &mut self,
        id: TaskId,
        signal: Option<RawSignal>,
        preserve_identity: bool,
    ) {
        if !preserve_identity {
            let _continuation = self
                .suspension_of_task(id)
                .and_then(|record| record.take_continuation());
            self.forget_task_suspensions(id);
        }
        let frames = self.take_task_frames(id).unwrap_or_default();
        self.discard_frames(frames, signal);
        let _ = self.remove_task(id);
    }

    /// Discard the frames of a discarded evaluation, together with the jobs they were evaluating.
    fn discard_frames(&mut self, mut frames: FrameStack, signal: Option<RawSignal>) {
        while let Some(frame) = frames.pop() {
            match frame {
                Frame::Job(mut job_frame) => {
                    let job = Rc::clone(&job_frame.job);
                    crate::parse_execution::finish_abandoned_job_frame(self, job_frame.as_mut());
                    self.discard_job_entry(&job, signal);
                }
                Frame::Populate(mut frame) => {
                    crate::parse_execution::abandon_populate_frame(self, frame.as_mut());
                }
                _ => {}
            }
        }
    }

    /// Discard `job`'s stages and hand its processes to the reaper.
    ///
    /// A discarded job's entry stays in the table while it has processes to reap: an entry removed
    /// early leaves them unreaped. A job whose stages never ran as separate processes has nothing
    /// to reap, so its entry is removed when its evaluation is discarded. A signal terminates the
    /// processes; with no signal they are left running, which is what discarding the evaluation
    /// means before a detachment is specified.
    fn discard_job_entry(&mut self, job: &Rc<Job>, signal: Option<RawSignal>) {
        for task_id in self.job_task_ids(job) {
            self.discard_task_evaluation(task_id, signal, false);
        }
        for process in job.processes() {
            if process.task_id.get().is_some() {
                // The stage's evaluation is discarded; it never ran as a separate process.
                if let Some(signal) = signal {
                    process.status.set(ProcStatus::from_signal(signal));
                }
                process.completed.store(true);
            } else if let Some(signal) = signal
                && let Some(pid) = process.pid()
            {
                // SAFETY: `kill(2)` only reads the two scalar arguments.
                unsafe { libc::kill(pid.get(), signal.code()) };
            }
        }
        if job.is_completed() {
            let _ = crate::parse_execution::remove_job(self, job);
        }
    }

    /// Return whether `job` has a stage whose command the shell evaluates as a task.
    pub(crate) fn job_has_task_stages(&self, job: &Job) -> bool {
        job.processes()
            .iter()
            .any(|process| process.task_id.get().is_some())
    }

    /// Return whether a suspension names the job `job_id`.
    pub(crate) fn job_has_suspension(&self, job_id: InternalJobId) -> bool {
        self.suspensions_of_job.contains_key(&job_id)
    }

    /// Return whether every live stage of `job` is stopped and at least one is.
    ///
    /// A stage is stopped when its task is suspended, when its task's terminal read waits for the
    /// foreground, or when its process is stopped; a finished stage is compatible. The job
    /// therefore waits for a resume or foreground operation, and a running stage keeps it running.
    pub(crate) fn job_is_suspended(&self, job: &Job) -> bool {
        let mut has_stopped_stage = false;
        for process in job.processes() {
            if let Some(task_id) = process.task_id.get() {
                if self.task_is_suspended(*task_id) || self.task_is_terminal_read_stopped(*task_id)
                {
                    has_stopped_stage = true;
                } else if self
                    .task(*task_id)
                    .is_some_and(|task| task.lifecycle() != TaskLifecycle::Finished)
                {
                    return false;
                }
            } else if process.is_completed() {
            } else if process.is_stopped() {
                has_stopped_stage = true;
            } else {
                return false;
            }
        }
        has_stopped_stage
    }

    /// Return the status a stopped job reports: the status of its last stopped task, or the job's
    /// stop status when its stopped stages are processes.
    pub(crate) fn job_suspended_status(&self, job: &Job) -> Option<c_int> {
        let task_status = job
            .processes()
            .iter()
            .rev()
            .filter_map(|process| process.task_id.get().copied())
            .find(|task_id| {
                self.task_is_suspended(*task_id) || self.task_is_terminal_read_stopped(*task_id)
            })
            .and_then(|task_id| {
                self.task(task_id)
                    .map(|task| task.store().variables().last_status())
            });
        task_status.or_else(|| job.statuses().map(|statuses| statuses.status))
    }

    /// Run the job's tasks and process stages until the job completes, and return its status.
    pub(crate) fn run_until_job_completes(&mut self, job: &Job) -> Option<c_int> {
        loop {
            self.reap_and_wake();
            if !self.job_has_live_tasks(job) && job.is_completed() {
                break;
            }
            if self.job_with_internal_id(job.internal_job_id).is_none() {
                break;
            }
            let _ = self.run_scheduler(None);
            self.reap_and_wake();
            if !self.job_has_live_tasks(job) && job.is_completed() {
                break;
            }
            if self.job_with_internal_id(job.internal_job_id).is_none() {
                break;
            }
            if !self.wait_for_events(None) && !self.scheduler_has_runnable_tasks() {
                break;
            }
        }
        job.statuses().map(|statuses| statuses.status)
    }

    /// Return the task the evaluator runs.
    fn current_task(&self) -> &Task {
        self.tasks
            .get(self.current_task)
            .expect("the session task is present")
    }

    /// Return the task the evaluator runs for modification.
    pub(crate) fn current_task_mut(&mut self) -> &mut Task {
        self.tasks
            .get_mut(self.current_task)
            .expect("the session task is present")
    }

    /// Return the block descriptors and job group of the current task's evaluation.
    pub(crate) fn current_task_evaluation_context(&self) -> (IoChain, Option<JobGroupRef>) {
        let task = self.current_task();
        (task.block_io().clone(), task.job_group().cloned())
    }

    /// Return the block descriptors the current task evaluates under.
    pub(crate) fn current_task_block_io(&self) -> IoChain {
        self.current_task().block_io().clone()
    }

    /// Record the block descriptors and job group the current task's evaluation writes through.
    ///
    /// A resumption's destinations stay present for the segment's duration, composed at the task's
    /// inherited context: a frame that restores the context it replaced gets them composed again, so
    /// the segment keeps writing through the destinations the resuming command lent while captures it
    /// builds stay over them.
    pub(crate) fn set_current_task_evaluation_context(
        &mut self,
        mut block_io: IoChain,
        job_group: Option<JobGroupRef>,
    ) {
        let lent = self.current_task().segment_destinations();
        if !lent.is_empty() {
            let inherited = self.current_task().inherited_context_len();
            let index = inherited.min(block_io.0.len());
            for io in lent.into_iter().rev() {
                if !block_io.0.iter().any(|present| Arc::ptr_eq(present, &io)) {
                    block_io.0.insert(index, io);
                }
            }
        }
        self.current_task_mut()
            .set_evaluation_context(block_io, job_group);
    }

    /// Get the variables.
    pub fn vars(&self) -> &EnvStack {
        self.current_task().store().variables()
    }

    /// Get the function namespace.
    pub(crate) fn functions(&self) -> &function::FunctionStore {
        self.current_task().store().functions()
    }

    /// Get the function namespace for modification.
    pub(crate) fn functions_mut(&mut self) -> &mut function::FunctionStore {
        self.current_task_mut().store_mut().functions_mut()
    }

    /// Get the descriptors recorded for the current task.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn task_descriptors(&self) -> &TaskDescriptors {
        self.current_task().descriptors()
    }

    /// Get the descriptors recorded for the current task for modification.
    pub(crate) fn task_descriptors_mut(&mut self) -> &mut TaskDescriptors {
        self.current_task_mut().descriptors_mut()
    }

    /// Get the descriptor table of the current task.
    pub(crate) fn descriptor_table(&self) -> &DescriptorTable {
        self.current_task().descriptors().descriptor_table()
    }

    /// Get the descriptor table of the current task for modification.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn descriptor_table_mut(&mut self) -> &mut DescriptorTable {
        self.current_task_mut()
            .descriptors_mut()
            .descriptor_table_mut()
    }

    /// Return the descriptors a statement launched under `context` writes through: the current
    /// task's recorded descriptors beneath the evaluation's own redirections.
    pub(crate) fn evaluation_chain(&self, context: &IoChain) -> IoChain {
        let mut chain = self.descriptor_table().to_io_chain();
        chain.append(context);
        chain
    }

    /// Remove the current task's frame stack for evaluation.
    pub(crate) fn take_frame_stack(&mut self) -> FrameStack {
        std::mem::take(self.current_task_mut().frames_mut())
    }

    /// Restore the current task's frame stack after evaluation.
    pub(crate) fn restore_frame_stack(&mut self, frames: FrameStack) {
        *self.current_task_mut().frames_mut() = frames;
    }

    /// Create a task that evaluates a job stage's `frames`.
    ///
    /// The task inherits the descriptors the stage was launched with, and the stage's own redirections
    /// are the evaluation context the body runs under. The context also carries the inherited
    /// destinations themselves, because a destination that the shell holds in memory is not a
    /// descriptor and cannot be recorded in the task's table; a job launched from the task composes
    /// both, so the task's descriptors stay the base a resume replaces.
    pub(crate) fn create_stage_task(&mut self, frames: FrameStack, stage: StageTask) -> TaskId {
        let job = stage.job;
        let mut task = if stage.shares_variables {
            self.current_task().start_sharing_variables()
        } else {
            self.current_task().start_from()
        };
        task.descriptors_mut()
            .descriptor_table_mut()
            .record_from_chain(&stage.base_io);
        // A stage task evaluates at one block level below the task that launched it.
        task.blocks_mut().push(Block::scope_block(BlockType::Top));
        *task.frames_mut() = frames;
        let mut block_io = stage.base_io.clone();
        block_io.append(&stage.evaluation_io);
        let inherited_len = block_io.0.len();
        let job_group = stage.job_group.clone();
        task.set_stage(stage);
        task.set_evaluation_context(block_io, job_group);
        task.set_inherited_context_len(inherited_len);
        let task_id = self.tasks.insert(task);
        let record = Arc::new(SuspensionRecord::new(SuspensionForm::Task));
        record.record_identity_task(task_id);
        record.record_job(job);
        let handle = self.add_suspension(Arc::clone(&record));
        self.task_mut(task_id)
            .expect("the inserted task is present")
            .set_identity(handle, record);
        task_id
    }

    /// Record the task `id` as runnable.
    pub(crate) fn schedule_runnable_task(&mut self, id: TaskId) {
        if self
            .task_mut(id)
            .is_some_and(|task| task.transition_lifecycle_to(TaskLifecycle::Runnable))
        {
            self.scheduler.push(id);
        }
    }

    /// Return the next runnable task.
    pub(crate) fn take_runnable_task(&mut self) -> Option<TaskId> {
        self.scheduler.pop()
    }

    /// Record `id` as the next runnable task.
    pub(crate) fn push_runnable_task_front(&mut self, id: TaskId) {
        self.scheduler.push_front(id);
    }

    /// Return the job `id` denotes.
    pub(crate) fn job_with_internal_id(&self, id: InternalJobId) -> Option<Rc<Job>> {
        self.job_list
            .iter()
            .find(|job| job.internal_job_id == id)
            .cloned()
    }

    /// Remove the frames of the task `id` denotes.
    pub(crate) fn take_task_frames(&mut self, id: TaskId) -> Option<FrameStack> {
        self.tasks
            .get_mut(id)
            .map(|task| std::mem::take(task.frames_mut()))
    }

    /// Remove the task `id` denotes, releasing the event handlers it registered.
    pub(crate) fn remove_task(&mut self, id: TaskId) -> Option<Task> {
        let mut task = self.tasks.remove(id)?;
        // A task that is gone evaluates no queued event; the events a task queues are evaluated
        // before its evaluation completes.
        for dispatch in self.forget_pending_events(id) {
            event::retire_dropped(&dispatch);
        }
        for handler in task.take_event_handlers() {
            event::remove_handler(&handler);
        }
        Some(task)
    }

    /// Record an event handler the current task registers.
    pub(crate) fn record_event_handler(&mut self, handler: Arc<event::EventHandler>) {
        self.current_task_mut().record_event_handler(handler);
    }

    /// Return whether the evaluator is inside a file evaluation.
    pub(crate) fn is_evaluating_file(&self) -> bool {
        self.file_evaluation_depth > 0
    }

    /// Return the identity of the task the evaluator runs.
    pub(crate) fn current_task_id(&self) -> TaskId {
        self.current_task
    }

    /// Make `id` the task the evaluator runs.
    pub(crate) fn set_current_task(&mut self, id: TaskId) {
        self.current_task = id;
        // The process's current directory follows the task it evaluates.
        if let Some(cwd_fd) = self.task_descriptors().cwd_fd() {
            if let Err(err) = nix::unistd::fchdir(cwd_fd.as_ref()) {
                perror_nix("fchdir", err);
            }
        }
    }

    /// Block the task `id` on `reason`, as the evaluator does when its operation waits.
    ///
    /// A test records a reachable blocked state without evaluating an operation.
    #[cfg(test)]
    pub(crate) fn block_task_for_test(&mut self, id: TaskId, reason: WaitReason) {
        if let Some(task) = self.task_mut(id) {
            let _ = task.transition_lifecycle_to(TaskLifecycle::Blocked);
        }
        self.scheduler.block(id, reason);
    }

    /// Return whether the evaluator runs the session task.
    pub(crate) fn current_task_is_session(&self) -> bool {
        self.current_task == self.session_task
    }

    /// Return whether the current task is one of the process's own evaluations.
    pub(crate) fn current_task_is_evaluation_root(&self) -> bool {
        self.evaluation_roots.contains(&self.current_task)
    }

    /// Return whether the task `id` is one of the process's own evaluations.
    pub(crate) fn is_evaluation_root(&self, id: TaskId) -> bool {
        self.evaluation_roots.contains(&id)
    }

    /// Return the tasks the process's evaluator drives directly.
    pub(crate) fn evaluation_roots(&self) -> impl Iterator<Item = TaskId> + '_ {
        self.evaluation_roots.iter().copied()
    }

    /// Make `roots` the evaluations this process drives directly, with `session` as the session task.
    ///
    /// The session task records the process's completion after the roots finish, so the parser always
    /// has a task to attribute the completion events to. Every root is the process's own evaluation,
    /// so its `suspend` and `exec` have the process-level meaning. A root resumes from its retained
    /// frames, and one whose wait is not satisfied blocks again.
    pub(crate) fn install_evaluation_roots(&mut self, session: TaskId, roots: BTreeSet<TaskId>) {
        assert!(self.task(session).is_some(), "the session task is recorded");
        self.session_task = session;
        self.current_task = session;
        self.evaluation_roots = roots;
        let roots = self.evaluation_roots.clone();
        self.scheduler.retain(|id| roots.contains(&id));
        self.native_frame_holders.clear();
        self.pending_eval = None;
        self.pending_stage_job = None;
        self.pending_stage_assignments.clear();
        let libdata = self.libdata_mut();
        libdata.returning = false;
        libdata.loop_status = LoopStatus::Normals;
        libdata.exit_current_script = false;
        libdata.within_fish_init = false;
        let mut scope = self.scope();
        scope.is_cleaning_procs = false;
        self.set_scope(scope);
        for id in roots {
            if let Some(task) = self.task_mut(id) {
                let _ = task.transition_lifecycle_to(TaskLifecycle::Runnable);
            }
        }
    }

    /// Return the job whose stage the current task evaluates.
    pub(crate) fn current_stage_job(&self) -> Option<InternalJobId> {
        self.current_task()
            .stage()
            .map(|stage| stage.job)
            .or(self.pending_stage_job)
            .or_else(|| {
                self.current_task().frames().iter().rev().find_map(|frame| {
                    if let Frame::Stage(stage) = frame {
                        Some(stage.job.internal_job_id)
                    } else {
                        None
                    }
                })
            })
    }

    /// Return the job whose frames the current task evaluates, when it evaluates one.
    pub(crate) fn current_job(&self) -> Option<InternalJobId> {
        self.current_task()
            .frames()
            .iter()
            .rev()
            .find_map(|frame| match frame {
                Frame::Job(job) => Some(job.job.internal_job_id),
                Frame::Stage(stage) => Some(stage.job.internal_job_id),
                _ => None,
            })
    }

    /// Return the job and process index of the stage the current task evaluates.
    pub(crate) fn current_stage_process(&self) -> Option<(Rc<Job>, usize)> {
        let job_id = self.current_stage_job()?;
        let job = self.job_with_internal_id(job_id)?;
        let task = self.current_task();
        let process_index = if task.stage().is_some() {
            job.processes()
                .iter()
                .position(|process| process.task_id.get() == Some(&self.current_task_id()))?
        } else {
            task.frames().iter().rev().find_map(|frame| match frame {
                Frame::Stage(stage) if stage.job.internal_job_id == job_id => {
                    Some(stage.stage.process_index)
                }
                _ => None,
            })?
        };
        Some((job, process_index))
    }

    /// Return the job of the stage the enclosing task evaluates in place, while its builtin runs.
    pub(crate) fn pending_stage_job(&self) -> Option<InternalJobId> {
        self.pending_stage_job
    }

    /// Record the stage the enclosing task evaluates in place, with its variable assignments.
    pub(crate) fn set_pending_stage(
        &mut self,
        job: Option<InternalJobId>,
        assignments: Vec<ConcreteAssignment>,
    ) {
        self.pending_stage_job = job;
        self.pending_stage_assignments = assignments;
    }

    /// Return the variable assignments of the stage the enclosing task evaluates in place.
    pub(crate) fn pending_stage_assignments(&self) -> &[ConcreteAssignment] {
        &self.pending_stage_assignments
    }

    /// Finish the task the evaluator runs with the status its evaluation finishes at.
    pub(crate) fn finish_current_task_with_status(&mut self, status: c_int) {
        self.current_task_mut().set_completion_status(status);
        self.finish_current_task();
    }

    /// Finish the task the evaluator runs.
    pub(crate) fn finish_current_task(&mut self) {
        if let Some((_, record)) = self.current_task_mut().take_identity() {
            record.consume_state();
        }
        let _ = self
            .current_task_mut()
            .transition_lifecycle_to(TaskLifecycle::Finished);
    }

    /// Return the lifecycle stage of the task the evaluator runs.
    pub(crate) fn current_task_lifecycle(&self) -> TaskLifecycle {
        self.current_task().lifecycle()
    }

    /// Record that the task `id` waits for `reason`.
    pub(crate) fn register_blocked(&mut self, id: TaskId, reason: WaitReason) {
        self.scheduler.block(id, reason);
    }

    /// Return whether any condition of `reason` is satisfied now.
    fn wait_reason_ready(&self, reason: &WaitReason) -> bool {
        reason.conditions().iter().any(|condition| match condition {
            WaitCondition::Job(job_id) => self.job_with_internal_id(*job_id).is_none_or(|job| {
                job.is_completed() || job.is_stopped() || self.job_is_suspended(&job)
            }),
            WaitCondition::JobPoint(job_id) => self
                .job_with_internal_id(*job_id)
                .is_none_or(|job| job.is_completed() || self.job_is_suspended(&job)),
            WaitCondition::TaskPoint(task_id) => {
                self.task_lifecycle_of(*task_id).is_none_or(|lifecycle| {
                    matches!(
                        lifecycle,
                        TaskLifecycle::Blocked | TaskLifecycle::Suspended | TaskLifecycle::Finished
                    )
                })
            }
            WaitCondition::Child(pid) => self.wait_handle_status(*pid).is_some(),
            WaitCondition::TerminalRead(job_id) => self
                .job_with_internal_id(*job_id)
                .is_none_or(|job| job.is_foreground()),
            WaitCondition::Descriptor(wait) => poll_fd_ready_or_hangup(wait.fd, wait.readiness),
        })
    }

    /// Return whether any stage task of `job` has not finished.
    pub(crate) fn job_has_live_tasks(&self, job: &Job) -> bool {
        job.processes().iter().any(|process| {
            process
                .task_id
                .get()
                .and_then(|id| self.task(*id))
                .is_some_and(|task| task.lifecycle() != TaskLifecycle::Finished)
        })
    }

    /// Return every blocked task and its wait reason.
    pub(crate) fn blocked_tasks(&self) -> Vec<(TaskId, WaitReason)> {
        self.scheduler
            .blocked()
            .map(|(id, reason)| (id, reason.clone()))
            .collect()
    }

    /// Return whether a task can run.
    pub(crate) fn scheduler_has_runnable_tasks(&self) -> bool {
        self.scheduler.has_runnable()
    }

    /// Wake every blocked task whose wait is satisfied.
    ///
    /// The session task leaves the blocked registry because its evaluator resumes it directly.
    /// A running task is resumed in place by its own evaluator. A finished task is queued only so
    /// `step_stage_task` can record its stage completion; its lifecycle stays `Finished`.
    pub(crate) fn wake_ready_tasks(&mut self) {
        let waits: Vec<(TaskId, WaitReason)> = self
            .scheduler
            .blocked()
            .map(|(id, reason)| (id, reason.clone()))
            .collect();
        for (id, reason) in waits {
            if !self.wait_reason_ready(&reason) {
                continue;
            }
            if self.is_evaluation_root(id) {
                // The evaluator drives a root directly, so its lifecycle is what the driver reads.
                if let Some(task) = self.task_mut(id) {
                    let _ = task.transition_lifecycle_to(TaskLifecycle::Runnable);
                }
                self.scheduler.forget(id);
                continue;
            }
            let lifecycle = self.task(id).map(|task| task.lifecycle());
            let can_run = self
                .task_mut(id)
                .is_some_and(|task| task.transition_lifecycle_to(TaskLifecycle::Runnable));
            match lifecycle {
                Some(TaskLifecycle::Finished) => self.scheduler.wake(id),
                Some(TaskLifecycle::Running) => self.scheduler.forget(id),
                _ if can_run => self.scheduler.wake(id),
                _ => self.scheduler.forget(id),
            }
        }
    }

    /// Run the scheduler until the blocked task `target` is woken.
    pub(crate) fn run_scheduler_until(&mut self, target: TaskId) {
        self.run_scheduler(Some(target));
    }

    /// Run the scheduler, stopping when `target` wakes or when nothing is runnable.
    ///
    /// Each pass takes the tasks that are runnable when it begins and steps them once.  A task
    /// that becomes runnable while the pass runs waits for the next pass, so a nested evaluation
    /// cannot observe and step a task its caller already holds.
    pub(crate) fn run_scheduler(&mut self, target: Option<TaskId>) -> bool {
        self.reap_and_wake();
        let mut ran = false;
        loop {
            let mut runnable = Vec::new();
            while let Some(task_id) = self.take_runnable_task() {
                if self.is_evaluation_root(task_id) {
                    continue;
                }
                runnable.push(task_id);
            }
            if runnable.is_empty() && target.is_none() {
                break;
            }
            for task_id in runnable {
                self.step_stage_task(task_id);
                ran = true;
            }
            self.wake_ready_tasks();
            if let Some(target) = target {
                if self.scheduler.reason(target).is_none()
                    || signal_check_cancel() != 0
                    || fish_is_unwinding_for_exit()
                {
                    break;
                }
                let _ = self.wait_for_events(None);
                if self.scheduler.reason(target).is_none()
                    || signal_check_cancel() != 0
                    || fish_is_unwinding_for_exit()
                {
                    break;
                }
            } else if !self.scheduler_has_runnable_tasks() {
                break;
            }
        }
        ran
    }

    /// Run the scheduler until no task is runnable and none becomes ready.
    pub fn run_scheduler_to_quiescence(&mut self) {
        let _ = self.run_scheduler(None);
    }

    /// Reap the children that finished and wake the tasks their completion satisfies.
    pub(crate) fn reap_and_wake(&mut self) {
        process_mark_finished_children(self, /*block_ok=*/ false, None);
        proc_clean_jobs(self);
        self.wake_ready_tasks();
    }

    /// Wait for an event that satisfies a blocked task's wait or makes `fd` readable; return
    /// whether a blocked task was present.
    pub(crate) fn wait_for_task_events_or_fd(&mut self, fd: RawFd) -> bool {
        self.wait_for_events(Some(fd))
    }

    /// Wait for an event that satisfies a blocked task's wait.
    pub(crate) fn wait_for_events(&mut self, extra_fd: Option<RawFd>) -> bool {
        if self.scheduler.blocked().next().is_none() {
            return false;
        }

        let blocked_task_ids_before: Vec<TaskId> =
            self.scheduler.blocked().map(|(id, _)| id).collect();

        // Act on the events already reported before sleeping, so a notification that arrived while
        // no task was waiting still wakes its task.
        self.reap_and_wake();
        if self.scheduler_has_runnable_tasks()
            || blocked_task_ids_before
                .iter()
                .any(|id| self.scheduler.reason(*id).is_none())
        {
            return true;
        }

        let topic = topic_monitor::principal();
        let mut fds = FdReadySet::new();
        fds.add(topic.wakeup_fd(), Readiness::Readable);
        if let Some(fd) = self.forwarding_fd() {
            fds.add(fd, Readiness::Readable);
        }
        if let Some(fd) = extra_fd {
            fds.add(fd, Readiness::Readable);
        }
        for (_, reason) in self.scheduler.blocked() {
            for condition in reason.conditions() {
                if let WaitCondition::Descriptor(wait) = condition {
                    fds.add(wait.fd, wait.readiness);
                }
            }
        }
        fds.check(Timeout::Forever);
        topic.consume_wakeup();
        self.reap_and_wake();
        true
    }
    /// Replace the scoped evaluation data, restoring a saved value when a frame finishes.
    pub(crate) fn set_scope(&self, scope: ScopedData) {
        self.current_task().scoped_data().set(scope);
    }

    /// Return the task `id` denotes, or `None` when the identity is stale.
    pub(crate) fn task(&self, id: TaskId) -> Option<&Task> {
        self.tasks.get(id)
    }

    /// Return the lifecycle stage of the task `id` denotes.
    pub(crate) fn task_lifecycle_of(&self, id: TaskId) -> Option<TaskLifecycle> {
        self.task(id).map(Task::lifecycle)
    }

    /// Return the task `id` denotes for modification, or `None` when the identity is stale.
    pub(crate) fn task_mut(&mut self, id: TaskId) -> Option<&mut Task> {
        self.tasks.get_mut(id)
    }

    /// Record the blocking operation the task `id`'s stage is completing.
    pub(crate) fn set_task_operation(
        &mut self,
        id: TaskId,
        operation: crate::exec::StageOperation,
    ) {
        if let Some(task) = self.task_mut(id) {
            task.set_operation(operation);
        }
    }

    /// Take the blocking operation the task `id`'s stage is completing.
    pub(crate) fn take_task_operation(
        &mut self,
        id: TaskId,
    ) -> Option<crate::exec::StageOperation> {
        self.task_mut(id).and_then(Task::take_operation)
    }

    /// Return how many blocking operations the current task's stages record.
    ///
    /// A stage compares this before and after a builtin runs: a builtin that starts an operation
    /// adds one, while the operations an enclosing stage already records stay beneath it.
    pub(crate) fn current_task_operation_count(&self) -> usize {
        self.task(self.current_task_id())
            .map_or(0, Task::operation_count)
    }

    /// Start a task from the current task's store and return its identity.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn create_task(&mut self) -> TaskId {
        let task = self.current_task().start_from();
        self.tasks.insert(task)
    }

    /// Record `task` and return its identity.
    pub(crate) fn insert_task(&mut self, task: Task) -> TaskId {
        self.tasks.insert(task)
    }

    /// Get a copy of the scoped data.
    #[inline(always)]
    pub fn scope(&self) -> ScopedData {
        self.current_task().scoped_data().get()
    }

    /// Modify the scoped values for the duration of the caller's scope (or whenever the ParserScope is dropped).
    /// This accepts a closure which modifies the ScopedData, and returns a ParserScope which restores the
    /// data when dropped.
    pub fn push_scope<F: FnOnce(&mut ScopedData)>(&self, modifier: F) -> impl DerefMut + use<F> {
        self.current_task().scoped_data().scoped_mod(modifier)
    }

    /// Get the library data.
    pub fn libdata(&self) -> &LibraryData {
        &self.library_data
    }

    /// Get the library data, mutably.
    pub fn libdata_mut(&mut self) -> &mut LibraryData {
        &mut self.library_data
    }

    /// Get our wait handle store.
    pub fn wait_handles(&self) -> &WaitHandleStore {
        &self.wait_handles
    }
    pub fn mut_wait_handles(&mut self) -> &mut WaitHandleStore {
        &mut self.wait_handles
    }

    /// Return the processes the shell reaps without a job entry.
    pub(crate) fn disowned_processes(
        &mut self,
    ) -> &mut BTreeMap<Pid, crate::proc::DisownedOutcome> {
        &mut self.disowned_processes
    }

    /// Return the channel a detached process receives its carried statuses on.
    pub(crate) fn status_forwarding(&mut self) -> &mut Option<crate::proc::StatusForwarding> {
        &mut self.status_forwarding
    }

    /// Return the descriptor that becomes readable when a forwarded status arrives.
    pub(crate) fn forwarding_fd(&self) -> Option<RawFd> {
        self.status_forwarding
            .as_ref()
            .map(crate::proc::StatusForwarding::read_fd)
    }

    /// Wait for a topic change or for a status the detached process's parent forwards.
    ///
    /// This is the topic monitor's rule for a wait beside another readiness source: a notification
    /// already reported is acted on before the wait decision.
    pub(crate) fn wait_for_status_sources(&mut self) {
        let topic = topic_monitor::principal();
        let mut fds = FdReadySet::new();
        fds.add(topic.wakeup_fd(), Readiness::Readable);
        if let Some(fd) = self.forwarding_fd() {
            fds.add(fd, Readiness::Readable);
        }
        fds.check(Timeout::Forever);
        topic.consume_wakeup();
    }

    /// Return the recorded status of the child process `pid`.
    ///
    /// A completed child's handle is in the store; a running child's handle is recorded by its
    /// process, so the wait condition sees the same handle the observation will.
    pub(crate) fn wait_handle_status(&self, pid: Pid) -> Option<c_int> {
        if let Some(handle) = self.wait_handles.get_by_pid(pid)
            && let Some(status) = handle.status()
        {
            return Some(status);
        }
        for job in &self.job_list {
            for process in job.processes() {
                if process.pid() == Some(pid)
                    && let Some(handle) = process.wait_handle()
                    && let Some(status) = handle.status()
                {
                    return Some(status);
                }
            }
        }
        None
    }

    /// Record the completion of a background job whose stages are all tasks.
    pub(crate) fn record_task_job_completion(&mut self, completion: TaskJobCompletion) {
        if self
            .collected_job_statuses
            .remove(&completion.internal_job_id)
        {
            return;
        }
        self.task_job_completions.push(completion);
    }

    /// Record that a wait collected the status of the task-only job `internal_job_id`.
    pub(crate) fn mark_job_status_collected(&mut self, internal_job_id: InternalJobId) {
        self.collected_job_statuses.insert(internal_job_id);
    }

    /// Forget the collected-status marker of the job `internal_job_id` once its entry is gone.
    pub(crate) fn forget_collected_job_status(&mut self, internal_job_id: InternalJobId) {
        self.collected_job_statuses.remove(&internal_job_id);
    }

    /// Return the recorded task-only job completions in completion order.
    pub(crate) fn task_job_completions(&self) -> &[TaskJobCompletion] {
        &self.task_job_completions
    }

    /// Forget the completion of the task-only job `internal_job_id`.
    pub(crate) fn remove_task_job_completion(&mut self, internal_job_id: InternalJobId) {
        self.task_job_completions
            .retain(|completion| completion.internal_job_id != internal_job_id);
    }

    /// Get and set the last proc statuses.
    pub fn last_status(&self) -> c_int {
        self.vars().last_status()
    }
    pub fn last_statuses(&self) -> Statuses {
        self.vars().last_statuses()
    }
    pub fn set_last_statuses(&self, s: Statuses) {
        self.vars().set_last_statuses(s);
    }

    /// Cover of vars().set(), which also fires any returned event handlers.
    pub fn set_var_and_fire(
        &mut self,
        key: &wstr,
        mode: ParserEnvSetMode,
        vals: Vec<WString>,
    ) -> EnvStackSetResult {
        let res = self.set_var(key, mode, vals);
        if res == EnvStackSetResult::Ok {
            event::fire(self, Event::variable_set(key.to_owned()));
        }
        res
    }

    pub fn is_repainting(&self) -> bool {
        self.libdata().is_repaint
    }

    pub fn convert_env_set_mode(&self, mode: ParserEnvSetMode) -> EnvSetMode {
        EnvSetMode::new_with(mode.mode, mode.user, self.is_repainting())
    }

    /// Cover of vars().set(), without firing events
    pub fn set_var(
        &mut self,
        key: &wstr,
        mode: ParserEnvSetMode,
        vals: Vec<WString>,
    ) -> EnvStackSetResult {
        let mode = self.convert_env_set_mode(mode);
        self.vars().set(key, mode, vals)
    }

    /// Cover of vars().set_one(), without firing events
    pub fn set_one(
        &mut self,
        key: &wstr,
        mode: ParserEnvSetMode,
        val: WString,
    ) -> EnvStackSetResult {
        let mode = self.convert_env_set_mode(mode);
        self.vars().set_one(key, mode, val)
    }

    /// Cover of vars().set_empty(), without firing events
    pub fn set_empty(&mut self, key: &wstr, mode: ParserEnvSetMode) -> EnvStackSetResult {
        let mode = self.convert_env_set_mode(mode);
        self.vars().set_empty(key, mode)
    }

    /// Cover of vars().remove(), without firing events
    pub fn remove_var(&mut self, key: &wstr, mode: ParserEnvSetMode) -> EnvStackSetResult {
        let mode = self.convert_env_set_mode(mode);
        self.vars().remove(key, mode)
    }

    /// Update any universal variables and send event handlers.
    /// If `always` is set, then do it even if we have no pending changes (that is, look for
    /// changes from other fish instances); otherwise only sync if this instance has changed uvars.
    pub fn sync_uvars_and_fire(&mut self, always: bool) {
        if self.syncs_uvars {
            let evts = self.vars().universal_sync(always, self.is_repainting());
            for evt in evts {
                event::fire(self, evt);
            }
        }
    }

    /// Pushes a new block. Returns an id (index) of the block, which is stored in the parser.
    pub fn push_block(&mut self, mut block: Block) -> BlockId {
        block.src_filename = self.current_filename();
        block.src_node.clone_from(&self.current_node().borrow());
        if block.typ() != BlockType::Top {
            let new_scope = block.typ() == BlockType::FunctionCall { shadows: true };
            self.vars().push(new_scope);
        }

        let block_list = self.current_task_mut().blocks_mut();
        block_list.push(block);
        BlockId(block_list.len() - 1)
    }

    /// Remove the outermost block, asserting it's the given one.
    pub fn pop_block(&mut self, expected: BlockId) {
        let block = {
            let block_list = self.current_task_mut().blocks_mut();
            assert_eq!(expected.0, block_list.len() - 1);
            block_list.pop().unwrap()
        };
        if block.wants_pop_env() {
            self.vars().pop(self.is_repainting());
        }
    }

    /// Return the function name for the specified stack frame. Default is one (current frame).
    pub fn get_function_name(&self, level: i32) -> Option<WString> {
        if level == 0 {
            // Return the function name for the level preceding the most recent breakpoint. If there
            // isn't one return the function name for the current level.
            // Walk until we find a breakpoint, then take the next function.
            return self
                .blocks_iter_rev()
                .skip_while(|b| b.typ() != BlockType::Breakpoint)
                .find_map(|b| match b.data() {
                    Some(BlockData::Function { name, .. }) => Some(name.clone()),
                    _ => None,
                });
        }

        self.blocks_iter_rev()
            // Historical: If we want the topmost function, but we are really in a file sourced by a
            // function, don't consider ourselves to be in a function.
            .take_while(|b| !(level == 1 && b.typ() == BlockType::Source))
            .map(|b| (b, 0))
            .map(|(b, level)| {
                if b.is_function_call() {
                    (b, level + 1)
                } else {
                    (b, level)
                }
            })
            .skip_while(|(_, l)| *l != level)
            .inspect(|(b, _)| debug_assert!(b.is_function_call()))
            .map(|(b, _)| {
                let Some(BlockData::Function { name, .. }) = b.data() else {
                    unreachable!()
                };
                name.clone()
            })
            .next()
    }

    /// Promotes a job to the front of the list.
    pub fn job_promote_at(&mut self, job_pos: usize) {
        // Move the job to the beginning.
        self.jobs_mut().rotate_left(job_pos);
    }

    /// Return whether `job` contains the stage the calling task evaluates.
    pub(crate) fn job_contains_calling_task(&self, job: &Job) -> bool {
        let current = self.current_task_id();
        job.processes()
            .iter()
            .any(|process| process.task_id.get() == Some(&current))
    }

    /// Return the job with the specified job ID. If id is none or 0, return the last job used.
    ///
    /// A job spec names the user-visible job, which is the group root. A nested job shares its
    /// group's id and is found through that job's stages, not through the spec. An entry carried
    /// across a detach has no spec: it exists for the continuation's frames to wait on, not as a
    /// job of this process.
    pub fn job_with_id(&self, job_id: MaybeJobId) -> Option<Rc<Job>> {
        for job in self.jobs() {
            if job_id.is_some() && job_id != job.job_id() {
                continue;
            }
            if job.flags().is_group_root && !job.flags().carried {
                return Some(job.clone());
            }
        }
        None
    }

    /// Returns the job with the given pid.
    pub fn job_get_from_pid(&self, pid: Pid) -> Option<Rc<Job>> {
        self.job_get_with_index_from_pid(pid).map(|t| t.1)
    }

    /// Returns the job and job index with the given pid.
    /// This assumes that all external jobs have a pid.
    pub fn job_get_with_index_from_pid(&self, pid: Pid) -> Option<(usize, Rc<Job>)> {
        for (i, job) in self.jobs().iter().enumerate() {
            for p in job.external_procs() {
                if p.pid().unwrap() == pid {
                    return Some((i, job.clone()));
                }
            }
        }
        None
    }

    /// Returns a new profile item if profiling is active. The caller should fill it in.
    /// The Parser will deallocate it.
    /// If profiling is not active, this returns None.
    pub fn create_profile_item(&mut self) -> Option<usize> {
        if PROFILING_ACTIVE.load() {
            let profile_items = &mut self.profile_items;
            profile_items.push(ProfileItem::new());
            return Some(profile_items.len() - 1);
        }
        None
    }

    pub fn profile_items_mut(&mut self) -> &mut Vec<ProfileItem> {
        &mut self.profile_items
    }

    /// Flush profiling data to the given filename.
    pub fn flush_profiling(&mut self, path: &OsStr) {
        // Save profiling information. OK to not use CLOEXEC here because this is called while fish is
        // exiting (and hence will not fork).
        let mut f = match std::fs::File::create(path) {
            Ok(f) => f,
            Err(err) => {
                flog!(
                    warning,
                    wgettext_fmt!(
                        "Could not write profiling information to file '%s': %s",
                        path.to_string_lossy(),
                        err.to_string()
                    )
                );
                return;
            }
        };
        let profile_items = &mut self.profile_items;
        print_profile(&*profile_items, &mut f);
        profile_items.clear();
    }

    pub fn get_backtrace(&self, src: &wstr, errors: &ParseErrorList) -> WString {
        let Some(err) = errors.first() else {
            return WString::new();
        };

        // Determine if we want to try to print a caret to point at the source error. The
        // err.source_start() <= src.size() check is due to the nasty way that slices work, which is
        // by rewriting the source.
        let mut which_line = 0;
        let mut skip_caret = true;
        if err.source_start != SOURCE_LOCATION_UNKNOWN && err.source_start <= src.len() {
            // Determine which line we're on.
            which_line = 1 + src[..err.source_start]
                .chars()
                .filter(|c| *c == '\n')
                .count();

            // Don't include the caret if we're interactive, this is the first line of text, and our
            // source is at its beginning, because then it's obvious.
            skip_caret = self.is_interactive() && which_line == 1 && err.source_start == 0;
        }

        let prefix = if let Some(filename) = self.current_filename() {
            if which_line > 0 {
                wgettext_fmt!(
                    "%s (line %u)",
                    user_presentable_path(&filename, self.vars()),
                    which_line
                )
            } else {
                user_presentable_path(&filename, self.vars())
            }
        } else {
            L!("fish").to_owned()
        };

        let mut output = err.describe_with_prefix(src, &prefix, self.is_interactive(), skip_caret);
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_utfstr(&self.stack_trace());
        output
    }

    /// Returns the file currently evaluated by the parser. This can be different than
    /// reader_current_filename, e.g. if we are evaluating a function defined in a different file
    /// than the one currently read.
    pub fn current_filename(&self) -> Option<FilenameRef> {
        self.blocks_iter_rev()
            .find_map(|b| match b.data() {
                Some(BlockData::Function { name, .. }) => self
                    .functions()
                    .get_props(name)
                    .and_then(|props| props.definition_file.clone()),
                Some(BlockData::Source { file, .. }) => Some(file.clone()),
                _ => None,
            })
            .or_else(|| self.current_filename.borrow().clone())
    }

    /// Return if we are interactive, which means we are executing a command that the user typed in
    /// (and not, say, a prompt).
    pub fn is_interactive(&self) -> bool {
        self.scope().is_interactive
    }

    /// Return a string representing the current stack trace.
    pub fn stack_trace(&self) -> WString {
        let mut line_cache = SourceLineCache::default();
        self.blocks_iter_rev()
            // Stop at event handler. No reason to believe that any other code is relevant.
            // It might make sense in the future to continue printing the stack trace of the code
            // that invoked the event, if this is a programmatic event, but we can't currently
            // detect that.
            .take_while(|b| b.typ() != BlockType::Event)
            .fold(WString::new(), |mut trace, b| {
                append_block_description_to_stack_trace(self, b, &mut trace, &mut line_cache);
                trace
            })
    }

    /// Return whether the number of functions in the stack exceeds our stack depth limit.
    pub fn function_stack_is_overflowing(&self) -> bool {
        // We are interested in whether the count of functions on the stack exceeds
        // FISH_MAX_STACK_DEPTH. We don't separately track the number of functions, but we can have a
        // fast path through the eval_level. If the eval_level is in bounds, so must be the stack depth.
        if self.scope().eval_level <= FISH_MAX_STACK_DEPTH {
            return false;
        }
        // Count the functions.
        let depth = self
            .blocks_iter_rev()
            .filter(|b| b.is_function_call())
            .count();
        depth > (FISH_MAX_STACK_DEPTH as usize)
    }

    /// Mark whether we should sync universal variables.
    pub fn set_syncs_uvars(&mut self, flag: bool) {
        self.syncs_uvars = flag;
    }

    /// Return the operation context for this parser.
    pub fn context(&mut self) -> OperationContext<'_> {
        OperationContext::foreground(
            self,
            Box::new(|| signal_check_cancel() != 0),
            EXPANSION_LIMIT_DEFAULT,
        )
    }

    /// Checks if the max eval depth has been exceeded
    pub fn is_eval_depth_exceeded(&self) -> bool {
        self.scope().eval_level >= FISH_MAX_EVAL_DEPTH
    }

    /// Return whether we should suppress certain error printing during tests.
    #[cfg(test)]
    pub fn test_only_suppress_stderr(&self) -> bool {
        self.test_only_suppress_stderr
    }

    #[cfg(not(test))]
    pub fn test_only_suppress_stderr(&self) -> bool {
        false
    }

    pub fn set_color_theme(&mut self, background_color: Option<&xterm_color::Color>) {
        let color_theme = match background_color.map(|c| c.perceived_lightness()) {
            Some(x) if x < 0.5 => L!("dark"),
            Some(_) => L!("light"),
            None => L!("unknown"),
        };
        if self
            .vars()
            .get(FISH_TERMINAL_COLOR_THEME_VAR)
            .is_some_and(|var| var.as_list() == [color_theme])
        {
            return;
        }
        flogf!(
            reader,
            "Setting %s to %s",
            FISH_TERMINAL_COLOR_THEME_VAR,
            color_theme
        );
        self.set_var_and_fire(
            FISH_TERMINAL_COLOR_THEME_VAR,
            ParserEnvSetMode::new(EnvMode::GLOBAL),
            vec![color_theme.to_owned()],
        );
    }
}

// Given a file path, return something nicer. Currently we just "unexpand" tildes.
fn user_presentable_path(path: &wstr, vars: &dyn Environment) -> WString {
    replace_home_directory_with_tilde(path, vars)
}

/// Print profiling information to the specified stream.
fn print_profile(items: &[ProfileItem], out: &mut File) {
    let col_width = 10;
    _ = out.write_all(
        format!(
            "{:^col_width$} {:^col_width$} Command\n",
            "Time (μs)", "Sum (μs)",
        )
        .as_bytes(),
    );
    for (idx, item) in items.iter().enumerate() {
        if item.skipped || item.cmd.is_empty() {
            continue;
        }

        let total_time = item.duration;

        // Compute the self time as the total time, minus the total time consumed by subsequent
        // items exactly one eval level deeper.
        let mut self_time = item.duration;
        for nested_item in items[idx + 1..].iter() {
            if nested_item.skipped {
                continue;
            }

            // If the eval level is not larger, then we have exhausted nested items.
            if nested_item.level <= item.level {
                break;
            }

            // If the eval level is exactly one more than our level, it is a directly nested item.
            if nested_item.level == item.level + 1 {
                self_time -= nested_item.duration;
            }
        }

        let level = item.level.unsigned_abs().saturating_add(1);
        _ = out.write_all(
            format!(
                "{:>col_width$} {:>col_width$} {:->level$} ",
                self_time, total_time, '>'
            )
            .as_bytes(),
        );
        let indentation_level = col_width + 1 + col_width + 1 + level + 1;
        let indented_cmd = item.cmd.replace(
            L!("\n"),
            &(WString::from("\n") + &wstr::repeat(L!(" "), indentation_level)[..]),
        );
        _ = out.write_all(&wcs2bytes(&indented_cmd));
        _ = out.write_all(b"\n");
    }
}

/// Append stack trace info for the block `b` to `trace`.
fn append_block_description_to_stack_trace(
    parser: &Parser,
    b: &Block,
    trace: &mut WString,
    line_cache: &mut SourceLineCache,
) {
    let mut print_source_location = false;
    match b.typ() {
        BlockType::FunctionCall { .. } => {
            let Some(BlockData::Function { name, args, .. }) = b.data() else {
                unreachable!()
            };
            trace.push_utfstr(&wgettext_fmt!("in function '%s'", name));
            // Print arguments on the same line.
            let mut args_str = WString::new();
            for arg in args {
                if !args_str.is_empty() {
                    args_str.push(' ');
                }
                // We can't quote the arguments because we print this in quotes.
                // As a special-case, add the empty argument as "".
                if !arg.is_empty() {
                    args_str.push_utfstr(&escape_string(
                        arg,
                        EscapeStringStyle::Script(EscapeFlags {
                            no_quoted: true,
                            ..Default::default()
                        }),
                    ));
                } else {
                    args_str.push_str("\"\"");
                }
            }
            if !args_str.is_empty() {
                trace.push(' ');
                // TODO: Escape these.
                trace.push_utfstr(&wgettext_fmt!("with arguments '%s'", args_str));
            }
            trace.push('\n');
            print_source_location = true;
        }
        BlockType::Subst => {
            trace.push_utfstr(&wgettext!("in command substitution"));
            trace.push('\n');
            print_source_location = true;
        }
        BlockType::Source => {
            let Some(BlockData::Source { file, .. }) = b.data() else {
                unreachable!()
            };
            let source_dest = file;
            trace.push_utfstr(&wgettext_fmt!(
                "from sourcing file %s",
                &user_presentable_path(source_dest, parser.vars())
            ));
            trace.push('\n');
            print_source_location = true;
        }
        BlockType::Event => {
            let Some(BlockData::Event(event)) = b.data() else {
                unreachable!()
            };
            let description = event::get_desc(parser, event);
            trace.push_utfstr(&wgettext_fmt!("in event handler: %s", &description));
            trace.push('\n');
            print_source_location = true;
        }
        BlockType::Top
        | BlockType::Begin
        | BlockType::SwitchBlock
        | BlockType::WhileBlock
        | BlockType::ForBlock
        | BlockType::IfBlock
        | BlockType::Breakpoint
        | BlockType::VariableAssignment => {}
    }

    if print_source_location {
        if let Some(file) = b.src_filename.as_ref() {
            trace.push_utfstr(&sprintf!(
                "\tcalled on line %d of file %s\n",
                b.src_lineno(line_cache).map_or(0, |n| n.get()),
                user_presentable_path(file, parser.vars())
            ));
        } else if parser.libdata().within_fish_init {
            trace.push_str("\tcalled during startup\n");
        }
    }
}

/// Types of blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BlockType {
    /// While loop block
    WhileBlock,
    /// For loop block
    ForBlock,
    /// If block
    IfBlock,
    /// Function invocation block
    FunctionCall { shadows: bool },
    /// Switch block
    SwitchBlock,
    /// Command substitution scope
    Subst,
    /// Outermost block
    #[default]
    Top,
    /// Unconditional block
    Begin,
    /// Block created by the . (source) builtin
    Source,
    /// Block created on event notifier invocation
    Event,
    /// Breakpoint block
    Breakpoint,
    /// Variable assignment before a command
    VariableAssignment,
}

/// Possible states for a loop.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum LoopStatus {
    /// current loop block executed as normal
    #[default]
    Normals,
    /// current loop block should be removed
    Breaks,
    /// current loop block should be skipped
    Continues,
}

#[cfg(test)]
mod tests {
    use super::{CancelBehavior, Parser};
    use crate::{
        ast::{self, Ast, JobList, Kind, Node, Traversal, is_same_node},
        env::EnvStack,
        expand::ExpandFlags,
        io::{IoBufferfill, IoChain},
        parse_constants::{
            ParseErrorCode, ParseIssue, ParseTokenType, ParseTreeFlags, StatementDecoration,
        },
        parse_util::{detect_errors_in_argument, detect_parse_errors},
        prelude::*,
        proc::{
            InternalJobId, Pid, SuspensionForm, SuspensionHandle, SuspensionRecord,
            SuspensionResolution,
        },
        reader::{fake_scoped_reader, reader_reset_interrupted},
        signal::{signal_clear_cancel, signal_reset_handlers, signal_set_handlers},
        task::{TaskLifecycle, WaitCondition, WaitReason},
        tests::prelude::*,
        wait_handle::WaitHandle,
    };
    use fish_wcstringutil::join_strings;
    use fish_widestring::str2wcstring;
    use libc::SIGINT;
    use std::collections::BTreeSet;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    /// One live stage state a job can be in.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum StageState {
        FinishedTask,
        RunningTask,
        SuspendedTask,
        TerminalReadTask,
        CompletedProcess,
        StoppedProcess,
        RunningProcess,
    }

    const STAGE_STATES: [StageState; 7] = [
        StageState::FinishedTask,
        StageState::RunningTask,
        StageState::SuspendedTask,
        StageState::TerminalReadTask,
        StageState::CompletedProcess,
        StageState::StoppedProcess,
        StageState::RunningProcess,
    ];

    /// The status every process stage records.
    const PROCESS_STATUS: libc::c_int = 7;

    /// Return whether `state` is a stopped stage.
    fn stage_is_stopped(state: StageState) -> bool {
        matches!(
            state,
            StageState::SuspendedTask | StageState::TerminalReadTask | StageState::StoppedProcess
        )
    }

    /// Return whether the live stages of `states` are stopped: every live stage stopped and at least
    /// one stopped.
    fn reference_job_is_stopped(states: &[StageState]) -> bool {
        states.iter().any(|state| stage_is_stopped(*state))
            && states.iter().all(|state| {
                *state == StageState::FinishedTask
                    || *state == StageState::CompletedProcess
                    || stage_is_stopped(*state)
            })
    }

    /// Build a job whose stages are in `states`, with point and process statuses fixed.
    fn build_job(parser: &mut Parser, states: &[StageState]) -> Rc<crate::proc::Job> {
        let mut processes = Vec::with_capacity(states.len());
        for &state in states {
            let mut process = crate::proc::Process::new();
            process
                .status
                .set(crate::proc::ProcStatus::from_exit_code(PROCESS_STATUS));
            match state {
                StageState::FinishedTask
                | StageState::RunningTask
                | StageState::SuspendedTask
                | StageState::TerminalReadTask => {
                    process.is_task_stage = true;
                    let task_id = parser.create_task();
                    let lifecycle = match state {
                        StageState::FinishedTask => TaskLifecycle::Finished,
                        StageState::SuspendedTask => TaskLifecycle::Suspended,
                        StageState::RunningTask | StageState::TerminalReadTask => {
                            TaskLifecycle::Runnable
                        }
                        _ => unreachable!(),
                    };
                    let task = parser.task_mut(task_id).expect("the created task");
                    let _ = task.transition_lifecycle_to(lifecycle);
                    let _ = process.task_id.set(task_id);
                }
                StageState::CompletedProcess => process.completed.store(true),
                StageState::StoppedProcess => process.stopped.store(true),
                StageState::RunningProcess => {}
            }
            processes.push(process);
        }
        let last = processes.len() - 1;
        processes[0].is_first_in_job = true;
        processes[last].is_last_in_job = true;
        let mut job =
            crate::proc::Job::new(crate::proc::JobProperties::default(), L!("job").to_owned());
        *job.processes_mut() = processes.into_boxed_slice();
        let job = Rc::new(job);

        let previous = parser.current_task_id();
        for (index, &state) in states.iter().enumerate() {
            let Some(task_id) = job.processes()[index].task_id.get().copied() else {
                continue;
            };
            if state == StageState::TerminalReadTask {
                parser.block_task_for_test(task_id, WaitReason::terminal_read(job.internal_job_id));
            }
            parser.set_current_task(task_id);
            parser.set_last_statuses(crate::env::Statuses::just(10 + index as libc::c_int));
        }
        parser.set_current_task(previous);
        job
    }

    #[test]
    #[serial]
    fn test_job_stopped_state_is_the_live_stage_aggregate() {
        test_init();
        let mut parser = TestParser::new();
        let mut products: Vec<Vec<StageState>> = Vec::new();
        for length in 1..=3 {
            let cases = STAGE_STATES.len().pow(length as u32);
            for case in 0..cases {
                let mut digits = case;
                let mut states = Vec::with_capacity(length);
                for _ in 0..length {
                    states.push(STAGE_STATES[digits % STAGE_STATES.len()]);
                    digits /= STAGE_STATES.len();
                }
                products.push(states);
            }
        }
        assert_eq!(products.len(), 7 + 7 * 7 + 7 * 7 * 7);

        for states in &products {
            let job = build_job(&mut parser, states);
            assert_eq!(
                parser.job_is_suspended(&job),
                reference_job_is_stopped(states),
                "the stopped aggregate of {states:?}"
            );
            let expected_status = states
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, state)| {
                    matches!(
                        state,
                        StageState::SuspendedTask | StageState::TerminalReadTask
                    )
                    .then_some(10 + index as libc::c_int)
                })
                .unwrap_or(PROCESS_STATUS);
            assert_eq!(
                parser.job_suspended_status(&job),
                Some(expected_status),
                "the stopped status of {states:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn test_job_has_live_stage_is_the_finished_stage_complement() {
        test_init();
        let mut parser = TestParser::new();
        for length in 1..=3 {
            let cases = STAGE_STATES.len().pow(length as u32);
            for case in 0..cases {
                let mut digits = case;
                let mut states = Vec::with_capacity(length);
                for _ in 0..length {
                    states.push(STAGE_STATES[digits % STAGE_STATES.len()]);
                    digits /= STAGE_STATES.len();
                }
                let job = build_job(&mut parser, &states);
                let expected = states.iter().any(|state| {
                    !matches!(
                        state,
                        StageState::FinishedTask | StageState::CompletedProcess
                    )
                });
                assert_eq!(
                    parser.job_has_live_stage(&job),
                    expected,
                    "the live stages of {states:?}"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn test_suspension_resolution_reports_the_suspension_state() {
        test_init();
        let mut parser = TestParser::new();
        let mut job = build_job(&mut parser, &[StageState::RunningProcess]);
        Rc::get_mut(&mut job)
            .expect("the built job is unshared")
            .group = Some(crate::job_group::JobGroup::create(
            L!("job").to_owned(),
            true,
        ));
        parser.job_add(Rc::clone(&job));

        let available = std::sync::Arc::new(crate::proc::SuspensionRecord::new(
            crate::proc::SuspensionForm::Task,
        ));
        available.record_job(job.internal_job_id);
        let handle = parser.add_suspension(std::sync::Arc::clone(&available));
        assert!(matches!(
            parser.find_suspension(handle),
            crate::proc::SuspensionResolution::Available(_)
        ));
        assert!(parser.live_job_of_suspension(&available).is_some());

        // A record with no live job still resolves; only a process-directed verb lacks a target.
        let orphan = std::sync::Arc::new(crate::proc::SuspensionRecord::new(
            crate::proc::SuspensionForm::Stream,
        ));
        let orphan_handle = parser.add_suspension(std::sync::Arc::clone(&orphan));
        assert!(matches!(
            parser.find_suspension(orphan_handle),
            crate::proc::SuspensionResolution::Available(_)
        ));
        assert!(parser.live_job_of_suspension(&orphan).is_none());

        // Consuming the record makes the handle report the consumed state, not the unknown one.
        assert!(matches!(
            parser.consume_suspension(handle),
            crate::proc::SuspensionResolution::Available(_)
        ));
        drop(available);
        assert!(matches!(
            parser.find_suspension(handle),
            crate::proc::SuspensionResolution::Consumed
        ));

        // A handle that was never allocated is unknown, even after a record was removed.
        let unknown = L!("^18446744073709551615");
        let unknown = SuspensionHandle::parse(unknown).expect("the word is a handle");
        assert!(matches!(
            parser.find_suspension(unknown),
            crate::proc::SuspensionResolution::Unknown
        ));
        assert!(parser.forget_suspension(handle).is_some());
        assert!(matches!(
            parser.find_suspension(handle),
            crate::proc::SuspensionResolution::Unknown
        ));
        assert!(parser.forget_suspension(orphan_handle).is_some());
    }

    #[test]
    #[serial]
    fn test_job_with_id_names_only_the_group_root() {
        test_init();
        let mut parser = TestParser::new();

        let mut root = build_job(&mut parser, &[StageState::RunningProcess]);
        let group = {
            let job = Rc::get_mut(&mut root).expect("the built job is unshared");
            job.group = Some(crate::job_group::JobGroup::create(
                L!("root").to_owned(),
                true,
            ));
            job.flags_mut().is_group_root = true;
            job.group.as_ref().expect("the root has a group").clone()
        };

        // A nested job shares its group's user-visible id, but the id names the group root.
        let mut nested = build_job(&mut parser, &[StageState::RunningProcess]);
        Rc::get_mut(&mut nested)
            .expect("the built job is unshared")
            .group = Some(group);
        parser.job_add(Rc::clone(&nested));
        assert!(parser.job_with_id(nested.job_id()).is_none());

        parser.job_add(Rc::clone(&root));
        assert_eq!(
            parser
                .job_with_id(nested.job_id())
                .map(|job| job.internal_job_id),
            Some(root.internal_job_id)
        );
    }

    #[test]
    #[serial]
    fn test_wait_conditions_wake_on_their_events() {
        test_init();
        let mut parser = TestParser::new();

        // A task point wakes a wait only once the observed task reaches one of its stops.
        let blocked = parser.create_task();
        let observed = parser.create_task();
        parser.block_task_for_test(
            blocked,
            WaitReason::composed(vec![WaitCondition::TaskPoint(observed)]),
        );
        parser.wake_ready_tasks();
        assert!(
            parser.blocked_tasks().iter().any(|(id, _)| *id == blocked),
            "a running task point is not an event"
        );
        let _ = parser
            .task_mut(observed)
            .expect("the observed task")
            .transition_lifecycle_to(TaskLifecycle::Suspended);
        parser.wake_ready_tasks();
        assert!(
            !parser.blocked_tasks().iter().any(|(id, _)| *id == blocked),
            "a suspended task reaches a point"
        );

        // A job point wakes on completion and on a task suspension, not on plain running.
        let mut running = build_job(&mut parser, &[StageState::RunningProcess]);
        Rc::get_mut(&mut running)
            .expect("the built job is unshared")
            .group = Some(crate::job_group::JobGroup::create(
            L!("job").to_owned(),
            true,
        ));
        parser.job_add(Rc::clone(&running));
        let waiting_on_running = parser.create_task();
        parser.block_task_for_test(
            waiting_on_running,
            WaitReason::composed(vec![WaitCondition::JobPoint(running.internal_job_id)]),
        );
        parser.wake_ready_tasks();
        assert!(
            parser
                .blocked_tasks()
                .iter()
                .any(|(id, _)| *id == waiting_on_running)
        );
        let mut stopped = build_job(&mut parser, &[StageState::StoppedProcess]);
        Rc::get_mut(&mut stopped)
            .expect("the built job is unshared")
            .group = Some(crate::job_group::JobGroup::create(
            L!("job").to_owned(),
            true,
        ));
        parser.job_add(Rc::clone(&stopped));
        let waiting_on_stopped = parser.create_task();
        parser.block_task_for_test(
            waiting_on_stopped,
            WaitReason::composed(vec![WaitCondition::JobPoint(stopped.internal_job_id)]),
        );
        parser.wake_ready_tasks();
        assert!(
            !parser
                .blocked_tasks()
                .iter()
                .any(|(id, _)| *id == waiting_on_stopped)
        );

        // A child condition wakes when its wait handle records a status, looked up through the
        // running job's process handle as well as the completed-handle store.
        let child_pid = crate::proc::Pid::new(4242);
        let handle = crate::wait_handle::WaitHandle::new(
            child_pid,
            InternalJobId::test_job(99),
            L!("child").to_owned(),
        );
        parser.mut_wait_handles().add(handle.clone());
        let waiting_on_child = parser.create_task();
        parser.block_task_for_test(
            waiting_on_child,
            WaitReason::composed(vec![WaitCondition::Child(child_pid)]),
        );
        parser.wake_ready_tasks();
        assert!(
            parser
                .blocked_tasks()
                .iter()
                .any(|(id, _)| *id == waiting_on_child)
        );
        handle.set_status_and_complete(7);
        parser.wake_ready_tasks();
        assert!(
            !parser
                .blocked_tasks()
                .iter()
                .any(|(id, _)| *id == waiting_on_child)
        );
    }

    #[test]
    #[serial]
    fn test_parser() {
        test_init();
        macro_rules! detect_errors {
            ($src:literal) => {
                detect_parse_errors(L!($src), None, true /* accept incomplete */)
            };
        }

        fn detect_argument_errors(src: &str) -> Result<(), ParseIssue> {
            let src = str2wcstring(src);
            let ast = ast::parse_argument_list(&src, ParseTreeFlags::default(), None);
            if ast.errored() {
                return ParseIssue::ERROR;
            }
            let args = &ast.top().arguments;
            let first_arg = args.first().expect("Failed to parse an argument");
            let mut errors = None;
            detect_errors_in_argument(first_arg, first_arg.source(&src), &mut errors)
        }

        // Testing block nesting
        assert!(
            detect_errors!("if; end").is_err(),
            "Incomplete if statement undetected"
        );
        assert!(
            detect_errors!("if test; echo").is_err(),
            "Missing end undetected"
        );
        assert!(
            detect_errors!("if test; end; end").is_err(),
            "Unbalanced end undetected"
        );

        // Testing detection of invalid use of builtin commands
        assert!(
            detect_errors!("case foo").is_err(),
            "'case' command outside of block context undetected"
        );
        assert!(
            detect_errors!("switch ggg; if true; case foo;end;end").is_err(),
            "'case' command outside of switch block context undetected"
        );
        assert!(
            detect_errors!("else").is_err(),
            "'else' command outside of conditional block context undetected"
        );
        assert!(
            detect_errors!("else if").is_err(),
            "'else if' command outside of conditional block context undetected"
        );
        assert!(
            detect_errors!("if false; else if; end").is_err(),
            "'else if' missing command undetected"
        );

        assert!(
            detect_errors!("break").is_err(),
            "'break' command outside of loop block context undetected"
        );

        assert!(
            detect_errors!("break --help").is_ok(),
            "'break --help' incorrectly marked as error"
        );

        assert!(
            detect_errors!("while false ; function foo ; break ; end ; end ").is_err(),
            "'break' command inside function allowed to break from loop outside it"
        );

        assert!(
            detect_errors!("exec ls|less").is_err() && detect_errors!("echo|return").is_err(),
            "Invalid pipe command undetected"
        );

        assert!(
            detect_errors!("for i in foo ; switch $i ; case blah ; break; end; end ").is_ok(),
            "'break' command inside switch falsely reported as error"
        );

        assert!(
            detect_errors!("or cat | cat").is_ok() && detect_errors!("and cat | cat").is_ok(),
            "boolean command at beginning of pipeline falsely reported as error"
        );

        assert!(
            detect_errors!("cat | and cat").is_err(),
            "'and' command in pipeline not reported as error"
        );

        assert!(
            detect_errors!("cat | or cat").is_err(),
            "'or' command in pipeline not reported as error"
        );

        assert!(
            detect_errors!("cat | exec").is_err() && detect_errors!("exec | cat").is_err(),
            "'exec' command in pipeline not reported as error"
        );

        assert!(
            detect_errors!("begin ; end arg").is_err(),
            "argument to 'end' not reported as error"
        );

        assert!(
            detect_errors!("switch foo ; end arg").is_err(),
            "argument to 'end' not reported as error"
        );

        assert!(
            detect_errors!("if true; else if false ; end arg").is_err(),
            "argument to 'end' not reported as error"
        );

        assert!(
            detect_errors!("if true; else ; end arg").is_err(),
            "argument to 'end' not reported as error"
        );

        assert!(
            detect_errors!("begin ; end 2> /dev/null").is_ok(),
            "redirection after 'end' wrongly reported as error"
        );

        assert_eq!(
            detect_errors!("true | "),
            ParseIssue::INCOMPLETE,
            "unterminated pipe not reported properly"
        );

        assert_eq!(
            detect_errors!("echo (\nfoo\n  bar"),
            ParseIssue::INCOMPLETE,
            "unterminated multiline subshell not reported properly"
        );

        assert_eq!(
            detect_errors!("begin ; true ; end | "),
            ParseIssue::INCOMPLETE,
            "unterminated pipe not reported properly"
        );

        assert_eq!(
            detect_errors!(" | true "),
            ParseIssue::ERROR,
            "leading pipe not reported properly"
        );

        assert_eq!(
            detect_errors!("true | # comment"),
            ParseIssue::INCOMPLETE,
            "comment after pipe not reported as incomplete"
        );

        assert!(
            detect_errors!("true | # comment \n false ").is_ok(),
            "comment and newline after pipe wrongly reported as error"
        );

        assert_eq!(
            detect_errors!("true | ; false "),
            ParseIssue::ERROR,
            "semicolon after pipe not detected as error"
        );

        assert!(
            detect_argument_errors("foo").is_ok(),
            "simple argument reported as error"
        );

        assert!(
            detect_argument_errors("''").is_ok(),
            "Empty string reported as error"
        );

        assert!(
            detect_argument_errors("foo$$").unwrap_err().error,
            "Bad variable expansion not reported as error"
        );

        assert!(
            detect_argument_errors("foo$@").unwrap_err().error,
            "Bad variable expansion not reported as error"
        );

        // Within command substitutions, we should be able to detect everything that
        // detect_errors! can detect.
        assert!(
            detect_argument_errors("foo(cat | or cat)")
                .unwrap_err()
                .error,
            "Bad command substitution not reported as error"
        );

        assert!(
            detect_errors!("false & ; and cat").is_err(),
            "'and' command after background not reported as error"
        );

        assert!(
            detect_errors!("true & ; or cat").is_err(),
            "'or' command after background not reported as error"
        );

        assert!(
            detect_errors!("true & ; not cat").is_ok(),
            "'not' command after background falsely reported as error"
        );

        assert!(
            detect_errors!("if true & ; end").is_err(),
            "backgrounded 'if' conditional not reported as error"
        );

        assert!(
            detect_errors!("if false; else if true & ; end").is_err(),
            "backgrounded 'else if' conditional not reported as error"
        );

        assert!(
            detect_errors!("while true & ; end").is_err(),
            "backgrounded 'while' conditional not reported as error"
        );

        assert!(
            detect_errors!("true | || false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("|| false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("&& false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("true ; && false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("true ; || false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("true || && false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("true && || false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert!(
            detect_errors!("true && && false").is_err(),
            "bogus boolean statement error not detected"
        );

        assert_eq!(
            detect_errors!("true && "),
            ParseIssue::INCOMPLETE,
            "unterminated conjunction not reported properly"
        );

        assert!(
            detect_errors!("true && \n true").is_ok(),
            "newline after && reported as error"
        );

        assert_eq!(
            detect_errors!("true || \n"),
            ParseIssue::INCOMPLETE,
            "unterminated conjunction not reported properly"
        );

        assert_eq!(
            detect_errors!("begin ; echo hi; }"),
            ParseIssue::ERROR,
            "closing of unopened brace statement not reported properly"
        );

        assert_eq!(
            detect_errors!("begin {"), // }
            ParseIssue::INCOMPLETE,
            "brace after begin not reported properly"
        );
        assert_eq!(
            detect_errors!("a=b {"), // }
            ParseIssue::INCOMPLETE,
            "brace after variable override not reported properly"
        );
    }

    #[test]
    #[serial]
    fn test_new_parser_correctness() {
        test_init();
        macro_rules! validate {
            ($src:expr, $ok:expr) => {
                let ast = ast::parse(L!($src), ParseTreeFlags::default(), None);
                assert_eq!(ast.errored(), !$ok);
            };
        }
        validate!("; ; ; ", true);
        validate!("if ; end", false);
        validate!("if true ; end", true);
        validate!("if true; end ; end", false);
        validate!("if end; end ; end", false);
        validate!("if end", false);
        validate!("end", false);
        validate!("for i i", false);
        validate!("for i in a b c ; end", true);
        validate!("begin end", true);
        validate!("begin; end", true);
        validate!("begin if true; end; end;", true);
        validate!("begin if true ; echo hi ; end; end", true);
        validate!("true && false || false", true);
        validate!("true || false; and true", true);
        validate!("true || ||", false);
        validate!("|| true", false);
        validate!("true || \n\n false", true);
    }

    #[test]
    #[serial]
    fn test_new_parser_correctness_by_fuzzing() {
        test_init();
        let fuzzes = [
            L!("if"),
            L!("else"),
            L!("for"),
            L!("in"),
            L!("while"),
            L!("begin"),
            L!("function"),
            L!("switch"),
            L!("case"),
            L!("end"),
            L!("and"),
            L!("or"),
            L!("not"),
            L!("command"),
            L!("builtin"),
            L!("foo"),
            L!("|"),
            L!("^"),
            L!("&"),
            L!(";"),
        ];

        // Generate a list of strings of all keyword / token combinations.
        let mut src = WString::new();
        src.reserve(128);

        // Given that we have an array of 'fuzz_count' strings, we wish to enumerate all permutations of
        // 'len' values. We do this by incrementing an integer, interpreting it as "base fuzz_count".
        fn string_for_permutation(
            fuzzes: &[&wstr],
            len: usize,
            permutation: usize,
        ) -> Option<WString> {
            let mut remaining_permutation = permutation;
            let mut out_str = WString::new();
            for _i in 0..len {
                let idx = remaining_permutation % fuzzes.len();
                remaining_permutation /= fuzzes.len();
                out_str.push_utfstr(fuzzes[idx]);
                out_str.push(' ');
            }
            // Return false if we wrapped.
            (remaining_permutation == 0).then_some(out_str)
        }

        let max_len = 5;
        for len in 0..max_len {
            // We wish to look at all permutations of 4 elements of 'fuzzes' (with replacement).
            // Construct an int and keep incrementing it.
            let mut permutation = 0;
            while let Some(src) = string_for_permutation(&fuzzes, len, permutation) {
                permutation += 1;
                ast::parse(&src, ParseTreeFlags::default(), None);
            }
        }
    }

    // Test the LL2 (two token lookahead) nature of the parser by exercising the special builtin and
    // command handling. In particular, 'command foo' should be a decorated statement 'foo' but 'command
    // -help' should be an undecorated statement 'command' with argument '--help', and NOT attempt to
    // run a command called '--help'.
    #[test]
    #[serial]
    fn test_new_parser_ll2() {
        test_init();
        // Parse a statement, returning the command, args (joined by spaces), and the decoration. Returns
        // true if successful.
        fn test_1_parse_ll2(src: &wstr) -> Option<(WString, WString, StatementDecoration)> {
            let ast = ast::parse(src, ParseTreeFlags::default(), None);
            if ast.errored() {
                return None;
            }

            // Get the statement. Should only have one.
            let mut statement = None;
            for n in Traversal::new(ast.top()) {
                if let Kind::DecoratedStatement(tmp) = n.kind() {
                    assert!(
                        statement.is_none(),
                        "More than one decorated statement found in '{}'",
                        src
                    );
                    statement = Some(tmp);
                }
            }
            let statement = statement.expect("No decorated statement found");

            // Return its decoration and command.
            let out_deco = statement.decoration();
            let out_cmd = statement.command.source(src).to_owned();

            // Return arguments separated by spaces.
            let out_joined_args = join_strings(
                &statement
                    .args_or_redirs
                    .iter()
                    .filter(|a| a.is_argument())
                    .map(|a| a.source(src))
                    .collect::<Vec<_>>(),
                ' ',
            );

            Some((out_cmd, out_joined_args, out_deco))
        }
        macro_rules! validate {
            ($src:expr, $cmd:expr, $args:expr, $deco:expr) => {
                let (cmd, args, deco) = test_1_parse_ll2(L!($src)).unwrap();
                assert_eq!(cmd, L!($cmd));
                assert_eq!(args, L!($args));
                assert_eq!(deco, $deco);
            };
        }

        validate!("echo hello", "echo", "hello", StatementDecoration::None);
        validate!(
            "command echo hello",
            "echo",
            "hello",
            StatementDecoration::Command
        );
        validate!(
            "exec echo hello",
            "echo",
            "hello",
            StatementDecoration::Exec
        );
        validate!(
            "command command hello",
            "command",
            "hello",
            StatementDecoration::Command
        );
        validate!("command -- less", "less", "", StatementDecoration::Command);
        validate!(
            "command -- less -R",
            "less",
            "-R",
            StatementDecoration::Command
        );
        validate!("builtin -- -q", "-q", "", StatementDecoration::Builtin);
        validate!("exec -- -a", "-a", "", StatementDecoration::Exec);
        validate!(
            "builtin command hello",
            "command",
            "hello",
            StatementDecoration::Builtin
        );
        validate!(
            "command --help",
            "command",
            "--help",
            StatementDecoration::None
        );
        validate!("command -h", "command", "-h", StatementDecoration::None);
        validate!("command", "command", "", StatementDecoration::None);
        validate!("command -", "command", "-", StatementDecoration::None);
        validate!("command --", "command", "--", StatementDecoration::None);
        validate!(
            "builtin --names",
            "builtin",
            "--names",
            StatementDecoration::None
        );
        validate!("function", "function", "", StatementDecoration::None);
        validate!(
            "function --help",
            "function",
            "--help",
            StatementDecoration::None
        );

        // Verify that 'function -h' and 'function --help' are plain statements but 'function --foo' is
        // not (issue #1240).
        macro_rules! check_function_help {
            ($src:expr, $kind:pat) => {
                let ast = ast::parse(L!($src), ParseTreeFlags::default(), None);
                assert!(!ast.errored());
                assert_eq!(
                    Traversal::new(ast.top())
                        .filter(|n| matches!(n.kind(), $kind))
                        .count(),
                    1
                );
            };
        }
        check_function_help!("function -h", ast::Kind::DecoratedStatement(_));
        check_function_help!("function --help", ast::Kind::DecoratedStatement(_));
        check_function_help!("function --foo; end", ast::Kind::FunctionHeader(_));
        check_function_help!("function foo; end", ast::Kind::FunctionHeader(_));
    }

    #[test]
    #[serial]
    fn test_new_parser_ad_hoc() {
        test_init();
        // Very ad-hoc tests for issues encountered.

        // Ensure that 'case' terminates a job list.
        let src = L!("switch foo ; case bar; case baz; end");
        let ast = ast::parse(src, ParseTreeFlags::default(), None);
        assert!(!ast.errored());
        // Expect two CaseItems. The bug was that we'd
        // try to run a command 'case'.
        assert_eq!(
            Traversal::new(ast.top())
                .filter(|n| matches!(n.kind(), ast::Kind::CaseItem(_)))
                .count(),
            2
        );

        // Ensure that naked variable assignments don't hang.
        // The bug was that "a=" would produce an error but not be consumed,
        // leading to an infinite loop.

        // By itself it should produce an error.
        let ast = ast::parse(L!("a="), ParseTreeFlags::default(), None);
        assert!(ast.errored());

        let flags = ParseTreeFlags {
            leave_unterminated: true,
            ..ParseTreeFlags::default()
        };

        // If we are leaving things unterminated, this should not produce an error.
        // i.e. when typing "a=" at the command line, it should be treated as valid
        // because we don't want to color it as an error.
        let ast = ast::parse(L!("a="), flags, None);
        assert!(!ast.errored());

        let mut errors = vec![];
        ast::parse(L!("begin; echo ("), flags, Some(&mut errors));
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].code,
            ParseErrorCode::TokenizerUnterminatedSubshell
        );

        errors.clear();
        ast::parse(L!("for x in ("), flags, Some(&mut errors));
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].code,
            ParseErrorCode::TokenizerUnterminatedSubshell
        );

        errors.clear();
        ast::parse(L!("begin; echo '"), flags, Some(&mut errors));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, ParseErrorCode::TokenizerUnterminatedQuote);

        let src = L!("time -- -q");
        let ast = ast::parse(src, ParseTreeFlags::default(), None);
        assert!(!ast.errored());
        let command = Traversal::new(ast.top())
            .filter_map(|n| match n.kind() {
                ast::Kind::DecoratedStatement(ds) => Some(ds.command.source(src).to_owned()),
                _ => None,
            })
            .next()
            .unwrap();
        assert_eq!(command, L!("-q"));
    }

    #[test]
    #[serial]
    fn test_new_parser_errors() {
        test_init();
        macro_rules! validate {
            ($src:expr, $expected_code:expr) => {
                let mut errors = vec![];
                let ast = ast::parse(L!($src), ParseTreeFlags::default(), Some(&mut errors));
                assert!(ast.errored());
                assert_eq!(
                    errors.into_iter().map(|e| e.code).collect::<Vec<_>>(),
                    vec![$expected_code],
                );
            };
        }

        validate!("echo 'abc", ParseErrorCode::TokenizerUnterminatedQuote);
        validate!("'", ParseErrorCode::TokenizerUnterminatedQuote);
        validate!("echo (abc", ParseErrorCode::TokenizerUnterminatedSubshell);

        validate!("end", ParseErrorCode::UnbalancingEnd);
        validate!("echo hi ; end", ParseErrorCode::UnbalancingEnd);

        validate!("else", ParseErrorCode::UnbalancingElse);
        validate!("if true ; end ; else", ParseErrorCode::UnbalancingElse);

        validate!("case", ParseErrorCode::UnbalancingCase);
        validate!("if true ; case ; end", ParseErrorCode::UnbalancingCase);

        validate!("begin ; }", ParseErrorCode::UnbalancingBrace);

        validate!("true | and", ParseErrorCode::AndOrInPipeline);

        validate!("a=", ParseErrorCode::BareVariableAssignment);
    }

    #[test]
    #[serial]
    fn test_eval_recursion_detection() {
        test_init();
        // Ensure that we don't crash on infinite self recursion and mutual recursion.
        let parser = &mut TestParser::new().suppressing_stderr();
        parser.eval(
            L!("function recursive ; recursive ; end ; recursive; "),
            &IoChain::new(),
        );

        parser.eval(
            L!(concat!(
                "function recursive1 ; recursive2 ; end ; ",
                "function recursive2 ; recursive1 ; end ; recursive1; ",
            )),
            &IoChain::new(),
        );
    }

    #[test]
    #[serial]
    fn test_eval_illegal_exit_code() {
        test_init();
        let TestParser {
            ref mut parser,
            ref mut pushed_dirs,
        } = TestParser::new().suppressing_stderr();
        macro_rules! validate {
            ($cmd:expr, $result:expr) => {
                parser.eval($cmd, &IoChain::new());
                let exit_status = parser.last_status();
                assert_eq!(exit_status, parser.last_status());
            };
        }

        // We need to be in an empty directory so that none of the wildcards match a file that might be
        // in the fish source tree. In particular we need to ensure that "?" doesn't match a file
        // named by a single character. See issue #3852.
        parser.pushd(pushed_dirs, "test/temp");
        validate!(L!("echo -n"), STATUS_CMD_OK.unwrap());
        validate!(L!("pwd"), STATUS_CMD_OK.unwrap());
        validate!(L!("UNMATCHABLE_WILDCARD*"), STATUS_UNMATCHED_WILDCARD);
        validate!(L!("UNMATCHABLE_WILDCARD**"), STATUS_UNMATCHED_WILDCARD);
        validate!(L!("?"), STATUS_UNMATCHED_WILDCARD);
        validate!(L!("abc?def"), STATUS_UNMATCHED_WILDCARD);
        parser.popd(pushed_dirs);
    }

    #[test]
    #[serial]
    fn test_eval_empty_function_name() {
        test_init();
        let parser = &mut TestParser::new().suppressing_stderr();
        parser.eval(
            L!("function '' ; echo fail; exit 42 ; end ; ''"),
            &IoChain::new(),
        );
    }

    #[test]
    #[serial]
    fn test_expand_argument_list() {
        test_init();
        let parser = &mut TestParser::new();
        let comps: Vec<WString> = Parser::expand_argument_list(
            L!("alpha 'beta gamma' delta"),
            ExpandFlags::default(),
            &mut parser.context(),
        )
        .into_iter()
        .map(|c| c.completion)
        .collect();
        assert_eq!(comps, &[L!("alpha"), L!("beta gamma"), L!("delta"),]);
    }

    fn test_1_cancellation(parser: &mut Parser, src: &wstr) {
        let filler = IoBufferfill::create().unwrap();
        let delay = Duration::from_millis(100);
        #[allow(clippy::unnecessary_cast)]
        let thread = unsafe { libc::pthread_self() } as usize;
        std::thread::spawn(move || {
            // Wait a while and then SIGINT the main thread.
            std::thread::sleep(delay);
            unsafe {
                libc::pthread_kill(thread as libc::pthread_t, SIGINT);
            }
        });
        let mut io = IoChain::new();
        io.push(filler.clone());
        let res = parser.eval(src, &io);
        let buffer = IoBufferfill::finish(filler);
        assert_eq!(
            buffer.len(),
            0,
            "Expected 0 bytes in out_buff, but instead found {} bytes, for command {}",
            buffer.len(),
            src
        );
        assert!(res.status.signal_exited() && res.status.signal_code() == SIGINT);
    }

    #[test]
    #[serial]
    fn test_cancellation() {
        test_init();
        let parser = &mut Parser::new(EnvStack::new(), CancelBehavior::Clear);
        let mut reader = fake_scoped_reader(parser);
        let parser = &mut *reader.parser;

        printf!("Testing Ctrl-C cancellation. If this hangs, that's a bug!\n");

        // Enable fish's signal handling here.
        signal_set_handlers(true);

        // This tests that we can correctly ctrl-C out of certain loop constructs, and that nothing gets
        // printed if we do.

        // Here the command substitution is an infinite loop. echo never even gets its argument, so when
        // we cancel we expect no output.
        test_1_cancellation(parser, L!("echo (while true ; echo blah ; end)"));

        // Nasty infinite loop that doesn't actually execute anything.
        test_1_cancellation(
            parser,
            L!("echo (while true ; end) (while true ; end) (while true ; end)"),
        );
        test_1_cancellation(parser, L!("while true ; end"));
        test_1_cancellation(parser, L!("while true ; echo nothing > /dev/null; end"));
        test_1_cancellation(parser, L!("for i in (while true ; end) ; end"));

        signal_reset_handlers();

        // Ensure that we don't think we should cancel.
        reader_reset_interrupted();
        signal_clear_cancel();
    }

    // Helper for testing a simple ast traversal.
    // The ast is always for the command 'true;'.
    struct TrueSemiAstTester<'a> {
        // The AST we are testing.
        ast: &'a Ast,

        // Expected parent-child relationships, in the order we expect to encounter them.
        parent_child: Box<[(&'a dyn Node, &'a dyn Node)]>,
    }

    impl<'a> TrueSemiAstTester<'a> {
        const TRUE_SEMI: &'static wstr = L!("true;");
        fn new(ast: &'a Ast) -> Self {
            let job_list: &JobList = ast.top();
            let job_conjunction = &job_list[0];
            let job_pipeline = &job_conjunction.job;
            let variable_assignment_list = &job_pipeline.variables;
            let statement = &job_pipeline.statement;

            let decorated_statement = statement
                .as_decorated_statement()
                .expect("Expected decorated_statement");
            let command = &decorated_statement.command;
            let args_or_redirs = &decorated_statement.args_or_redirs;
            let job_continuation = &job_pipeline.continuation;
            let job_conjunction_continuation = &job_conjunction.continuations;
            let semi_nl = job_conjunction.semi_nl.as_ref().expect("Expected semi_nl");

            // Helpful parent-child map, such that the children are in the order that we expect to encounter them
            // in the AST.
            let parent_child: &[(&'a dyn Node, &'a dyn Node)] = &[
                (job_list, job_conjunction),
                (job_conjunction, job_pipeline),
                (job_pipeline, variable_assignment_list),
                (job_pipeline, statement),
                (statement, decorated_statement),
                (decorated_statement, command),
                (decorated_statement, args_or_redirs),
                (job_pipeline, job_continuation),
                (job_conjunction, job_conjunction_continuation),
                (job_conjunction, semi_nl),
            ];
            Self {
                ast,
                parent_child: Box::from(parent_child),
            }
        }

        // Expected nodes, in-order.
        fn expected_nodes(&self) -> Vec<&'a dyn Node> {
            let mut expected: Vec<&dyn Node> = vec![self.ast.top()];
            expected.extend(self.parent_child.iter().map(|&(_p, c)| c));
            expected
        }

        // Helper function to construct the parent list of a given node, such at the first entry is
        // the node itself, and the last entry is the root node.
        fn get_parents<'s>(
            &'s self,
            node: &'a dyn Node,
        ) -> impl Iterator<Item = &'a dyn Node> + 's {
            let mut next = Some(node);
            std::iter::from_fn(move || {
                let out = next?;
                next = self
                    .parent_child
                    .iter()
                    .find_map(|&(p, c)| is_same_node(c, out).then_some(p));
                Some(out)
            })
        }
    }

    #[test]
    fn test_ast() {
        // Light testing of the AST and traversals.
        let ast = ast::parse(
            TrueSemiAstTester::TRUE_SEMI,
            ParseTreeFlags::default(),
            None,
        );
        let tester = TrueSemiAstTester::new(&ast);

        // Walk the AST and collect all nodes.
        // See is_same_node comments for why we can't use assert_eq! here.
        let found = ast.walk().collect::<Vec<_>>();
        let expected = tester.expected_nodes();
        assert_eq!(found.len(), expected.len());
        for idx in 0..found.len() {
            assert!(is_same_node(found[idx], expected[idx]));
        }

        // Walk and check parents.
        let mut traversal = ast.walk();
        while let Some(node) = traversal.next() {
            let expected_parents = tester.get_parents(node).collect::<Vec<_>>();
            let found_parents = traversal.parent_nodes().collect::<Vec<_>>();
            assert_eq!(found_parents.len(), expected_parents.len());
            for idx in 0..found_parents.len() {
                assert!(is_same_node(found_parents[idx], expected_parents[idx]));
            }
        }

        // Find the decorated statement.
        let decorated_statement = ast
            .walk()
            .find(|n| matches!(n.kind(), ast::Kind::DecoratedStatement(_)))
            .expect("Expected decorated statement");

        // Test the skip feature. Don't descend into the decorated_statement.
        let expected_skip: Vec<&dyn Node> = expected
            .iter()
            .copied()
            .filter(|&n| {
                // Discard nodes who have the decorated_statement as a parent,
                // excepting the decorated_statement itself.
                tester
                    .get_parents(n)
                    .skip(1)
                    .all(|p| !is_same_node(p, decorated_statement))
            })
            .collect();

        let mut found = vec![];
        let mut traversal = ast.walk();
        while let Some(node) = traversal.next() {
            if is_same_node(node, decorated_statement) {
                traversal.skip_children(node);
            }
            found.push(node);
        }
        assert_eq!(found.len(), expected_skip.len());
        for idx in 0..found.len() {
            assert!(is_same_node(found[idx], expected_skip[idx]));
        }
    }

    #[test]
    #[should_panic]
    fn test_traversal_skip_children_panics() {
        // Test that we panic if we try to skip children of a node that is not the current node.
        let ast = ast::parse(L!("true;"), ParseTreeFlags::default(), None);
        let mut traversal = ast.walk();
        while let Some(node) = traversal.next() {
            if matches!(node.kind(), ast::Kind::DecoratedStatement(_)) {
                // Should panic as we can only skip the current node.
                traversal.skip_children(ast.top());
            }
        }
    }

    #[test]
    #[should_panic]
    fn test_traversal_parent_panics() {
        // Can only get the parent of nodes still on the stack.
        let ast = ast::parse(L!("true;"), ParseTreeFlags::default(), None);
        let mut traversal = ast.walk();
        let mut decorated_statement = None;
        while let Some(node) = traversal.next() {
            if let Kind::DecoratedStatement(_) = node.kind() {
                decorated_statement = Some(node);
            } else if node.as_token().map(|t| t.token_type()) == Some(ParseTokenType::End) {
                // should panic as the decorated_statement is not on the stack.
                _ = traversal.parent(decorated_statement.unwrap());
            }
        }
    }

    #[test]
    #[serial]
    fn test_install_evaluation_roots_drives_the_carried_tasks() {
        test_init();
        let mut parser = TestParser::new();
        let session = parser.session_task_id();
        let carried = parser.create_task();
        let outsider = parser.create_task();
        parser.block_task_for_test(outsider, WaitReason::job(InternalJobId::test_job(1)));
        parser.block_task_for_test(carried, WaitReason::job(InternalJobId::test_job(2)));

        parser.install_evaluation_roots(session, BTreeSet::from([session, carried]));

        assert_eq!(parser.session_task_id(), session);
        assert_eq!(parser.current_task_id(), session);
        assert!(parser.current_task_is_evaluation_root());
        assert!(parser.is_evaluation_root(carried));
        assert!(!parser.is_evaluation_root(outsider));
        assert_eq!(
            parser.task_lifecycle_of(carried),
            Some(TaskLifecycle::Runnable),
            "a carried root resumes from its retained frames"
        );

        let blocked: Vec<_> = parser
            .blocked_tasks()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(
            blocked.contains(&carried),
            "a carried task's wait is kept for the driver to satisfy"
        );
        assert!(
            !blocked.contains(&outsider),
            "a task outside the carried evaluation has no wait in this process"
        );
    }

    #[test]
    #[serial]
    fn test_retain_tasks_drops_the_state_outside_the_evaluation() {
        test_init();
        let mut parser = TestParser::new();
        let session = parser.session_task_id();
        let kept = parser.create_task();
        let dropped = parser.create_task();

        let removed = parser.retain_tasks(&BTreeSet::from([session, kept]));

        assert_eq!(removed, vec![dropped]);
        assert!(parser.task(session).is_some());
        assert!(parser.task(kept).is_some());
        assert!(parser.task(dropped).is_none());
    }

    #[test]
    #[serial]
    fn test_reset_process_namespaces_clears_the_parent_records() {
        test_init();
        let mut parser = TestParser::new();
        let handle = parser.add_suspension(Arc::new(SuspensionRecord::new(SuspensionForm::Task)));
        parser.mut_wait_handles().add(WaitHandle::new(
            Pid::new(4321),
            InternalJobId::test_job(1),
            L!("probe").to_owned(),
        ));

        parser.reset_process_namespaces();

        assert_eq!(
            parser.wait_handles().size(),
            0,
            "the shell's wait handles are not the detached process's"
        );
        assert!(
            matches!(
                parser.find_suspension(handle),
                SuspensionResolution::Unknown
            ),
            "the shell's suspensions are not the detached process's"
        );
    }
}
