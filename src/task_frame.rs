//! The resumable frames of a task's evaluation.
//!
//! A frame records one pending operation and the state that continues it. The evaluator keeps a
//! stack of frames: it advances the top frame, pushes a child frame when the operation begins a
//! nested construct, and resumes the parent with the child's outcome when that child completes.
//! A frame holds only node references, indices, block identities and the saved scoped data, so a
//! frame stack can be retained while a task waits.

use crate::ast;
use crate::env::Statuses;
use crate::event::{Event, EventHandler};
use crate::exec::{PartialPipes, PendingStage, TaskWriteOperation};
use crate::expand::Expansion;
use crate::function::{FunctionProperties, FunctionStore, PendingAutoload};
use crate::io::{IoChain, IoDataRef};
use crate::parse_execution::{ArgumentExpansion, AssignmentExpansion, EndExecutionReason};
use crate::parse_tree::{NodeRef, ParsedSourceRef};
use crate::parser::{BlockId, BlockType, ScopedData};
use crate::proc::{Job, Process, ProcessType};
use crate::redirection::RedirectionSpecList;
use crate::timer::TimerHandle;
use fish_widestring::WString;
use std::rc::Rc;
use std::sync::Arc;

/// A task's stack of evaluation frames.
#[derive(Default, Clone)]
pub(crate) struct FrameStack(Vec<Frame>);

impl FrameStack {
    /// Return an empty frame stack.
    pub fn new() -> FrameStack {
        FrameStack(Vec::new())
    }

    /// Return whether the stack holds no frame.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Push a frame on top of the stack.
    pub fn push(&mut self, frame: Frame) {
        self.0.push(frame);
    }

    /// Pop the top frame.
    pub fn pop(&mut self) -> Option<Frame> {
        self.0.pop()
    }

    /// Iterate over the frames from the bottom of the stack.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Frame> {
        self.0.iter()
    }

    /// Iterate over the frames from the bottom of the stack for modification.
    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut Frame> {
        self.0.iter_mut()
    }
}

/// One frame of a task's evaluation.
#[derive(Clone)]
pub(crate) enum Frame {
    /// The remaining conjunctions of one command list.
    JobList(JobListFrame),
    /// The remaining jobs of one and-or list.
    AndorJobList(AndorJobListFrame),
    /// The remaining jobs of one conjunction.
    Conjunction(ConjunctionFrame),
    /// One statement, awaiting the control construct it selects.
    Statement(StatementFrame),
    /// One job being populated into its processes.
    Populate(Box<PopulateFrame>),
    /// One simple block job, awaiting the block statement it evaluates.
    SimpleBlockJob(Box<SimpleBlockJobFrame>),
    /// One function call, awaiting the function body.
    FunctionCall(Box<FunctionCallFrame>),
    /// One job, awaiting its process stages and shell-evaluated stages.
    Job(Box<JobFrame>),
    /// One shell-evaluated job stage.
    Stage(Box<StageFrame>),
    /// A begin or brace block, awaiting its body.
    Begin(BeginFrame),
    /// An outcome awaiting delivery to the frame below it.
    Result(ResultFrame),
    /// An `eval` source, awaiting its command list.
    Eval(EvalFrame),
    /// One if statement, at its current clause or body.
    If(IfFrame),
    /// One while statement, at its condition or body.
    While(WhileFrame),
    /// One for statement, at its current iteration.
    For(ForFrame),
    /// One switch statement, awaiting its matching case body.
    Switch(SwitchFrame),
}

impl Frame {
    /// Remove the destinations a resumption lent from the contexts this frame retains.
    pub(crate) fn forget_segment_destinations(&mut self, lent: &[IoDataRef]) {
        let scrub = |chain: &mut IoChain| {
            chain
                .0
                .retain(|io| !lent.iter().any(|lent| Arc::ptr_eq(lent, io)));
        };
        match self {
            Frame::Populate(frame) => scrub(&mut frame.block_io),
            Frame::Job(frame) => scrub(&mut frame.block_io),
            Frame::Stage(frame) => {
                if let Some(chain) = &mut frame.block_io_before {
                    scrub(chain);
                }
                scrub(&mut frame.stage.chain);
                scrub(&mut frame.stage.evaluation_io);
                if let crate::task::PipelineResultDestination::Enclosing(chain) =
                    &mut frame.stage.pipeline_result_destination
                {
                    scrub(chain);
                }
            }
            Frame::Eval(frame) => {
                if let EvalKind::NotFound { io_before, .. } = &mut frame.kind
                    && let Some(chain) = io_before
                {
                    scrub(chain);
                }
            }
            _ => (),
        }
    }

    /// Return the parsed source this frame evaluates.
    pub(crate) fn parsed_source(&self) -> ParsedSourceRef {
        match self {
            Frame::JobList(frame) => frame.jobs.parsed_source_ref(),
            Frame::AndorJobList(frame) => frame.jobs.parsed_source_ref(),
            Frame::Conjunction(frame) => frame.conjunction.parsed_source_ref(),
            Frame::Statement(frame) => frame.statement.parsed_source_ref(),
            Frame::Populate(frame) => frame.parsed_source.clone(),
            Frame::SimpleBlockJob(frame) => frame.job_node.parsed_source_ref(),
            Frame::FunctionCall(frame) => frame.props.func_node.parsed_source_ref(),
            Frame::Job(frame) => frame.parsed_source.clone(),
            Frame::Stage(frame) => frame.parsed_source.clone(),
            Frame::Begin(frame) => frame.contents.parsed_source_ref(),
            Frame::Result(frame) => frame.source.clone(),
            Frame::Eval(frame) => frame.jobs.parsed_source_ref(),
            Frame::If(frame) => frame.statement.parsed_source_ref(),
            Frame::While(frame) => frame.header.parsed_source_ref(),
            Frame::For(frame) => frame.header.parsed_source_ref(),
            Frame::Switch(frame) => frame.statement.parsed_source_ref(),
        }
    }
}

/// The remaining conjunctions of one command list.
#[derive(Clone)]
pub(crate) struct JobListFrame {
    /// The command list.
    pub(crate) jobs: NodeRef<ast::JobList>,

    /// The index of the next conjunction to evaluate.
    pub(crate) next_conjunction: usize,

    /// The block whose `run_1_job` association the conjunctions use.
    pub(crate) associated_block: Option<BlockId>,

    /// Whether the frame's entry checks have run.
    pub(crate) checked: bool,

    /// The outcome of the last conjunction.
    pub(crate) result: EndExecutionReason,
}

/// The remaining jobs of one and-or list.
#[derive(Clone)]
pub(crate) struct AndorJobListFrame {
    /// The and-or list.
    pub(crate) jobs: NodeRef<ast::AndorJobList>,

    /// The index of the next job to evaluate.
    pub(crate) next_job: usize,

    /// The block whose `run_1_job` association the jobs use.
    pub(crate) associated_block: Option<BlockId>,

    /// The outcome of the last job.
    pub(crate) result: EndExecutionReason,
}

/// The remaining jobs of one conjunction.
#[derive(Clone)]
pub(crate) struct ConjunctionFrame {
    /// The conjunction.
    pub(crate) conjunction: NodeRef<ast::JobConjunction>,

    /// The block whose `run_1_job` association the jobs use.
    pub(crate) associated_block: Option<BlockId>,

    /// The job to run next: 0 is the conjunction's own job, and `i` is continuation `i - 1`.
    pub(crate) next_job: usize,

    /// Whether the conjunction's own `and` or `or` decorator has been tested.
    pub(crate) tested_decorator: bool,

    /// Whether a child frame is evaluating the current job.
    pub(crate) awaiting_child: bool,

    /// The outcome of the last job.
    pub(crate) result: EndExecutionReason,
}

/// One statement, awaiting the control construct it selects.
#[derive(Clone)]
pub(crate) struct StatementFrame {
    /// The statement.
    pub(crate) statement: NodeRef<ast::Statement>,

    /// The block whose `run_1_job` association the statement uses.
    pub(crate) associated_block: Option<BlockId>,

    /// Whether the selected construct has been pushed.
    pub(crate) started: bool,

    /// The expansion of a function definition's header, while it runs.
    pub(crate) header_expansion: Option<ArgumentExpansion>,
}

/// One simple block job, awaiting the block statement it evaluates.
#[derive(Clone)]
pub(crate) struct SimpleBlockJobFrame {
    /// The job whose statement is the simple block.
    pub(crate) job_node: NodeRef<ast::JobPipeline>,

    /// The job's statement.
    pub(crate) statement: NodeRef<ast::Statement>,

    /// The block whose `run_1_job` association the statement uses.
    pub(crate) associated_block: Option<BlockId>,

    /// Whether the job's setup has run.
    pub(crate) started: bool,

    /// The expansion of the job's variable assignments, while it runs.
    pub(crate) assignments: Option<AssignmentExpansion>,

    /// The variable-assignment block to pop when the statement completes.
    pub(crate) assignment_block: Option<BlockId>,

    /// The scoped data to restore when the job completes.
    pub(crate) scoped_data_before: ScopedData,

    /// The current pipeline node to restore when the job completes.
    pub(crate) node_before: Option<NodeRef<ast::JobPipeline>>,

    /// The timer whose drop prints the job's elapsed time.
    pub(crate) timer: Option<TimerHandle>,

    /// The profile entry to finish when the job completes.
    pub(crate) profile_item: Option<ProfileItemFinish>,
}

/// The profile entry a simple block job finishes when it completes.
#[derive(Clone)]
pub(crate) struct ProfileItemFinish {
    /// The profile item's identity.
    pub(crate) item_id: usize,

    /// The time the job started.
    pub(crate) start_time: i64,

    /// The evaluation level the job ran at.
    pub(crate) level: isize,

    /// Whether the profile record omits the job.
    pub(crate) skipped: bool,

    /// The command name the profile item records.
    pub(crate) command: WString,
}

/// The phase of a job frame.
#[derive(Clone, Copy)]
pub(crate) enum JobPhase {
    /// The process stages are being launched.
    Launch,

    /// The job observes its launched stages.
    Wait,
}

/// One job, awaiting its process stages and shell-evaluated stages.
pub(crate) struct JobFrame {
    /// The job the frame executes.
    pub(crate) job: Rc<Job>,

    /// The job's node.
    pub(crate) node: NodeRef<ast::JobPipeline>,

    /// The descriptors of the enclosing block.
    pub(crate) block_io: IoChain,

    /// The parsed source the job was built from.
    pub(crate) parsed_source: ParsedSourceRef,

    /// The profile entry the job finishes when it completes.
    pub(crate) profile_item: Option<ProfileItemFinish>,

    /// The stage at which a stream suspension appeared.
    pub(crate) suspended_at: Option<usize>,

    /// The terminal handoff for the job.
    pub(crate) handoff: crate::tty_handoff::TtyHandoff,

    /// The index of the next stage to launch.
    pub(crate) stage_launch_index: usize,

    /// The number of stages launched.
    pub(crate) processes_launched: usize,

    /// The read end of the pipe the next stage reads.
    pub(crate) pipe_read_for_next_stage: Option<Arc<std::os::fd::OwnedFd>>,

    /// The pipes of the deferred process.
    pub(crate) deferred_pipes: PartialPipes,

    /// The deferred process, when the job has one.
    pub(crate) deferred_process: Option<usize>,

    /// Whether the deferred process has been launched.
    pub(crate) deferred_stage_launched: bool,

    /// Whether the running stage is the deferred process.
    pub(crate) active_stage_is_deferred: bool,

    /// The index of the running stage.
    pub(crate) active_process_index: Option<usize>,

    /// Whether the pipeline was aborted.
    pub(crate) pipeline_aborted: bool,

    /// Whether a suspension named the job when the running stage started.
    pub(crate) suspension_present: bool,

    /// The control-flow reason a stage reported.
    pub(crate) end_reason: Option<EndExecutionReason>,

    /// The phase the job frame is in.
    pub(crate) phase: JobPhase,

    /// Whether the launch state has been initialised.
    pub(crate) started: bool,
}

impl Clone for JobFrame {
    fn clone(&self) -> Self {
        JobFrame {
            job: Rc::clone(&self.job),
            node: self.node.clone(),
            block_io: self.block_io.clone(),
            parsed_source: self.parsed_source.clone(),
            profile_item: self.profile_item.clone(),
            suspended_at: self.suspended_at,
            // The terminal ownership belongs to the original evaluation; a copy applies the
            // operations after the copy point without taking the terminal or changing protocols.
            handoff: self.handoff.copy_for_evaluation(),
            stage_launch_index: self.stage_launch_index,
            processes_launched: self.processes_launched,
            pipe_read_for_next_stage: self.pipe_read_for_next_stage.clone(),
            deferred_pipes: self.deferred_pipes.clone(),
            deferred_process: self.deferred_process,
            deferred_stage_launched: self.deferred_stage_launched,
            active_stage_is_deferred: self.active_stage_is_deferred,
            active_process_index: self.active_process_index,
            pipeline_aborted: self.pipeline_aborted,
            suspension_present: self.suspension_present,
            end_reason: self.end_reason,
            phase: self.phase,
            started: self.started,
        }
    }
}

/// One shell-evaluated job stage.
#[derive(Clone)]
pub(crate) struct StageFrame {
    /// The job the stage belongs to.
    pub(crate) job: Rc<Job>,

    /// The job's node.
    pub(crate) node: NodeRef<ast::JobPipeline>,

    /// The stage to run.
    pub(crate) stage: PendingStage,

    /// The block that holds the stage's variable assignments.
    pub(crate) assignment_block: Option<BlockId>,

    /// The scope block that holds the stage's evaluation.
    pub(crate) stage_scope_block: Option<BlockId>,

    /// Whether the stage's frames have been pushed.
    pub(crate) started: bool,

    /// Whether the stage completed and only reports its outcome.
    ///
    /// A stage whose command suspends the task completes before the task stops, so a resume reports
    /// the stage's outcome rather than running it again.
    pub(crate) stage_completed: bool,

    /// The words a resume delivered to this stage, in the write that is still moving them to the
    /// stage's retained output chain.
    pub(crate) delivery_write: Option<TaskWriteOperation>,

    /// The block descriptors before the stage's own chain applied.
    pub(crate) block_io_before: Option<IoChain>,

    /// The node that was current before the stage started.
    pub(crate) node_before: Option<Option<NodeRef<ast::JobPipeline>>>,

    /// The scoped data before the stage started.
    pub(crate) scoped_data_before: Option<ScopedData>,

    /// The job group nested jobs reuse before the stage started.
    pub(crate) job_group_before: Option<Option<crate::proc::JobGroupRef>>,

    /// The parsed source the stage was built from.
    pub(crate) parsed_source: ParsedSourceRef,

    /// How many blocking operations the task recorded when the stage began.
    ///
    /// A stage's own operation is the one at this depth; an operation an enclosing stage records
    /// stays beneath it.
    pub(crate) operation_depth: usize,

    /// The command counter before the `eval` source the stage requested ran.
    ///
    /// The stage that requested a source reports an empty source's status; a substitution child
    /// does not inherit that rule.
    pub(crate) eval_source_exec_count: Option<u64>,
}

/// One function call, awaiting the function body.
#[derive(Clone)]
pub(crate) struct FunctionCallFrame {
    /// The properties of the called function.
    pub(crate) props: Arc<FunctionProperties>,

    /// The function's arguments, with the function name first.
    pub(crate) argv: Vec<WString>,

    /// The block that holds the function's variables.
    pub(crate) function_block: Option<BlockId>,

    /// The scope block pushed for the function body.
    pub(crate) scope_block: Option<BlockId>,

    /// The command counter before the call.
    pub(crate) prev_exec_count: u64,
}

/// A begin or brace block, awaiting its body.
#[derive(Clone)]
pub(crate) struct BeginFrame {
    /// The block's body.
    pub(crate) contents: NodeRef<ast::JobList>,

    /// The block pushed for the body.
    pub(crate) block_id: BlockId,

    /// Whether the body has been pushed.
    pub(crate) started: bool,
}

/// An outcome awaiting delivery to the frame below it.
///
/// An event handler the evaluation fired runs between a frame and the outcome that frame produced,
/// so the outcome is recorded here and delivered when the handler completes.
#[derive(Clone)]
pub(crate) struct ResultFrame {
    /// The outcome the frame below receives, or `None` when the frame below continues where it
    /// stopped and receives no child outcome.
    pub(crate) result: Option<EndExecutionReason>,

    /// The parsed source the frame below evaluates.
    pub(crate) source: ParsedSourceRef,
}

/// An `eval` source, awaiting its command list.
#[derive(Clone)]
pub(crate) struct EvalFrame {
    /// The command list the eval source evaluates.
    pub(crate) jobs: NodeRef<ast::JobList>,

    /// What the source stands for.
    pub(crate) kind: EvalKind,

    /// The block pushed for the source.
    pub(crate) block_id: Option<BlockId>,
}

/// What an `eval` frame's source stands for.
#[derive(Clone)]
pub(crate) enum EvalKind {
    /// A source the `eval` builtin queued.
    Source {
        /// The block type the source evaluates under.
        block_type: BlockType,
    },

    /// A file the `source` builtin read, evaluated in the calling task's frames.
    ///
    /// The file's block, filename, non-interactive scope and `$argv` are established when the frame
    /// starts and restored when it completes, so a suspension inside the file retains them.
    File {
        /// The file the source names.
        filename: Arc<WString>,

        /// The arguments the file reads as `$argv`.
        argv: Vec<WString>,

        /// The file semantics the evaluation replaced, once it starts.
        file: Option<FileEvaluation>,
    },

    /// An event handler the task's evaluation fired.
    Event(EventEvaluation),

    /// A source a `resume --eval` evaluates at a suspension's cursor.
    ///
    /// The source's own suspension replaces the suspended continuation; a source that ends before
    /// suspending stops the task without stepping the retained frames. A suspended cursor source
    /// continues into the retained frames when it next completes.
    Cursor {
        /// Whether the source has suspended, so its continuation now includes the retained frames.
        resumed: bool,
    },

    /// The command-not-found handler.
    NotFound {
        /// The event block the handler's jobs run under.
        event: Event,
        /// The task's io chain the handler replaces, once the handler starts.
        io_before: Option<IoChain>,
        /// The statuses the handler restores.
        statuses: Statuses,
    },

    /// A function autoload.
    Autoload {
        /// The autoload whose source is evaluated.
        autoload: PendingAutoload,
        /// The function store the evaluation replaced, once the evaluation starts.
        functions_before: Option<FunctionStore>,
        /// The file semantics the evaluation replaced, for an embedded function file.
        file: Option<FileEvaluation>,
    },
}

/// The state of an event handler's evaluation in a task's frames.
#[derive(Clone)]
pub(crate) struct EventEvaluation {
    /// The event the handler answers.
    pub(crate) event: Event,

    /// The handler this evaluation runs.
    pub(crate) handler: Arc<EventHandler>,

    /// The function store the handler's function comes from, when its definition captured one.
    pub(crate) functions: Option<FunctionStore>,

    /// The statuses the event carried when it fired.
    pub(crate) statuses: Statuses,

    /// The store the evaluation replaced, once it starts.
    pub(crate) functions_before: Option<FunctionStore>,

    /// The scoped evaluation data the handler replaced, once it starts.
    pub(crate) scope_before: Option<ScopedData>,

    /// The statuses the handler restores when it completes, once it starts.
    pub(crate) statuses_before: Option<Statuses>,
}

/// The file semantics an evaluation replaces.
#[derive(Clone)]
pub(crate) struct FileEvaluation {
    /// The filename the evaluation replaces.
    pub(crate) filename_before: Option<Arc<WString>>,

    /// The scope the file evaluation replaces.
    pub(crate) scoped_before: ScopedData,

    /// Whether the evaluation counts as a file evaluation, which `exit` and `return` observe.
    pub(crate) counts_as_file: bool,
}

/// One job whose processes are being populated.
#[derive(Clone)]
pub(crate) struct PopulateFrame {
    /// The job before it is added to the job table.
    pub(crate) job: Job,

    /// The job's node.
    pub(crate) node: NodeRef<ast::JobPipeline>,

    /// The parsed source the job was read from.
    pub(crate) parsed_source: ParsedSourceRef,

    /// The processes of the stages populated so far.
    pub(crate) processes: Vec<Process>,

    /// The index of the stage being populated.
    pub(crate) stage_index: usize,

    /// The population levels, outermost first: a `not` statement, then the statement it negates.
    pub(crate) levels: Vec<PopulateLevel>,

    /// The phase of the newest level.
    pub(crate) phase: PopulatePhase,

    /// The command the command-word expansion produced.
    pub(crate) cmd: WString,

    /// The arguments the command-word expansion produced.
    pub(crate) args_from_cmd_expansion: Vec<WString>,

    /// The argument vector the process receives.
    pub(crate) cmd_args: Vec<WString>,

    /// The redirections the process receives.
    pub(crate) redirections: RedirectionSpecList,

    /// The process type the command resolves to.
    pub(crate) process_type: ProcessType,

    /// The path the external command resolves to.
    pub(crate) actual_cmd: WString,

    /// Whether the command is an implicit cd.
    pub(crate) use_implicit_cd: bool,

    /// The expansion of the command word.
    pub(crate) command_expansion: Option<Expansion>,

    /// The expansion of the newest plain level's argument list.
    pub(crate) argument_expansion: Option<ArgumentExpansion>,

    /// The index of the redirection item the newest level is expanding.
    pub(crate) redirection_index: usize,

    /// The expansion of the current redirection's target.
    pub(crate) redirection_expansion: Option<Expansion>,

    /// The redirection item the level is expanding.
    pub(crate) redirection_node: Option<NodeRef<ast::Redirection>>,

    /// The command-not-found effect of the newest level.
    pub(crate) not_found: Option<NotFoundState>,

    /// The function whose properties the newest level resolves.
    pub(crate) function: Option<FunctionResolution>,

    /// Whether the level's command was probed for an autoloadable function.
    pub(crate) function_probed: bool,

    /// Whether the frame waits for the job it posted.
    pub(crate) awaiting_job: bool,

    /// The profile item the frame finishes.
    pub(crate) profile_item: Option<ProfileItemFinish>,

    /// The timer the frame drops at the population-to-launch transition.
    pub(crate) timer: Option<TimerHandle>,

    /// The scope to restore when the frame completes.
    pub(crate) scope_before: ScopedData,

    /// The node to restore when the frame completes.
    pub(crate) node_before: Option<NodeRef<ast::JobPipeline>>,

    /// Whether the job starts in the background.
    pub(crate) background: bool,

    /// The block io chain the job launches with.
    pub(crate) block_io: IoChain,
}

/// One population level: a statement and the assignments in force for it.
#[derive(Clone)]
pub(crate) struct PopulateLevel {
    /// The statement the level populates.
    pub(crate) statement: NodeRef<ast::Statement>,

    /// The assignments the level applies before its statement.
    pub(crate) assignments: AssignmentExpansion,

    /// The assignment block to pop when the level's process population ends.
    pub(crate) block: Option<BlockId>,
}

/// The command-not-found effect one population level performs.
#[derive(Clone)]
pub(crate) struct NotFoundState {
    /// The path the handler receives as its first argument.
    pub(crate) command: WString,

    /// The handler arguments once the level's arguments are expanded.
    pub(crate) event_args: Vec<WString>,

    /// The step the effect is at.
    pub(crate) step: NotFoundStep,

    /// Whether the handler function's source was autoloaded.
    pub(crate) autoloaded: bool,

    /// Whether the handler's source evaluated.
    pub(crate) handler_ran: bool,
}

/// The step a command-not-found effect is at.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum NotFoundStep {
    /// The handler arguments are expanded.
    Arguments,

    /// The handler function is autoloaded.
    Autoload,

    /// The handler's source evaluates.
    Handler,
}

/// The function whose properties one population level resolves.
#[derive(Clone)]
pub(crate) struct FunctionResolution {
    /// The function name whose properties resolve.
    pub(crate) name: WString,

    /// Whether a failed resolution leaves the command as the `cd` builtin.
    pub(crate) implicit_cd: bool,

    /// Whether the function's source was autoloaded.
    pub(crate) autoloaded: bool,
}

/// The phase of one population level.
///
/// A decorated statement populates a normal (non-block) process; a block-family statement
/// populates a block process and skips the command phases.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PopulatePhase {
    /// The level's variable assignments are applied.
    Assignments,

    /// The command word is expanded.
    /// Expand a command which may contain variables, producing an expand command and possibly
    /// arguments. Prints an error message on error.
    Command,

    /// The command resolves to a process type and path.
    Resolve,

    /// The command-not-found handler evaluates.
    NotFound,

    /// The argument nodes are expanded.
    Arguments,

    /// The redirection items are expanded.
    Redirections,

    /// The function's properties are resolved, autoloading its source when it is absent.
    FunctionProps,

    /// The statement's process is populated.
    Populated,
}

/// The stage of an if statement.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum IfStage {
    /// A clause condition is being evaluated.
    Condition,

    /// A clause's and-or tail is being evaluated.
    Andor,

    /// A clause body is being evaluated.
    Body,

    /// The else body is being evaluated.
    Else,
}

/// One if statement, at its current clause or body.
#[derive(Clone)]
pub(crate) struct IfFrame {
    /// The if statement.
    pub(crate) statement: NodeRef<ast::IfStatement>,

    /// The block whose `run_1_job` association the conditions use.
    pub(crate) associated_block: Option<BlockId>,

    /// The clause index: 0 is the `if` clause, and `i` is `elseif_clauses[i - 1]`.
    pub(crate) clause_index: usize,

    /// The stage the frame evaluates.
    pub(crate) stage: IfStage,

    /// Whether a child frame is evaluating the current stage.
    pub(crate) awaiting_child: bool,

    /// The block pushed for a chosen body.
    pub(crate) body_block: Option<BlockId>,

    /// The if statement's outcome.
    pub(crate) result: EndExecutionReason,
}

/// The stage of a while statement.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum WhileStage {
    /// The condition conjunction is being evaluated.
    Condition,

    /// The condition's and-or tail is being evaluated.
    Andor,

    /// The loop body is being evaluated.
    Body,
}

/// One while statement, at its condition or body.
#[derive(Clone)]
pub(crate) struct WhileFrame {
    /// The while header.
    pub(crate) header: NodeRef<ast::WhileHeader>,

    /// The loop body.
    pub(crate) contents: NodeRef<ast::JobList>,

    /// The block whose `run_1_job` association the condition uses.
    pub(crate) associated_block: Option<BlockId>,

    /// Whether the frame's setup has run.
    pub(crate) started: bool,

    /// Whether the coming condition is the first one.
    pub(crate) first_condition: bool,

    /// The statuses to restore when the condition fails.
    pub(crate) saved_status: Statuses,

    /// The condition conjunction's outcome.
    pub(crate) condition_result: EndExecutionReason,

    /// The stage the frame evaluates.
    pub(crate) stage: WhileStage,

    /// Whether a child frame is evaluating the current stage.
    pub(crate) awaiting_child: bool,

    /// The block pushed for the loop body.
    pub(crate) body_block: Option<BlockId>,

    /// The while statement's outcome.
    pub(crate) result: EndExecutionReason,
}

/// The phase of a for statement's header expansion.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ForHeaderPhase {
    /// The variable name is expanded.
    VariableName,

    /// The loop values are expanded.
    Arguments,
}

/// The header expansion of a for statement, while it runs.
#[derive(Clone)]
pub(crate) struct ForHeaderExpansion {
    /// The phase the expansion is in.
    pub(crate) phase: ForHeaderPhase,

    /// The variable-name expansion.
    pub(crate) variable_name: Option<Expansion>,

    /// The argument expansion.
    pub(crate) arguments: Option<ArgumentExpansion>,
}

/// One for statement, at its current iteration.
#[derive(Clone)]
pub(crate) struct ForFrame {
    /// The for header.
    pub(crate) header: NodeRef<ast::ForHeader>,

    /// The loop body.
    pub(crate) contents: NodeRef<ast::JobList>,

    /// The header expansion, while it runs.
    pub(crate) header_expansion: Option<ForHeaderExpansion>,

    /// The loop variable, set when the frame starts.
    pub(crate) var_name: Option<WString>,

    /// The values the loop iterates over.
    pub(crate) arguments: Vec<WString>,

    /// The variable-set event fired for each value.
    pub(crate) event: Option<Event>,

    /// The index of the value to evaluate next.
    pub(crate) next_value: usize,

    /// The block pushed for the loop body.
    pub(crate) body_block: Option<BlockId>,

    /// Whether the frame's setup has run.
    pub(crate) started: bool,

    /// The for statement's outcome.
    pub(crate) result: EndExecutionReason,
}

/// One switch statement, awaiting its matching case body.
#[derive(Clone)]
pub(crate) struct SwitchFrame {
    /// The switch statement.
    pub(crate) statement: NodeRef<ast::SwitchStatement>,

    /// The block pushed for the case body.
    pub(crate) block_id: Option<BlockId>,

    /// The expansion of the switch value, while it runs.
    pub(crate) value_expansion: Option<Expansion>,

    /// The value the cases match, once the switch value is expanded.
    pub(crate) value: Option<WString>,

    /// The expansion of the current case's patterns, while it runs.
    pub(crate) case_expansion: Option<ArgumentExpansion>,

    /// The index of the case whose patterns are being matched.
    pub(crate) case_index: usize,

    /// The outcome of the case search, or of the case body.
    pub(crate) result: EndExecutionReason,

    /// Whether a child frame is evaluating the case body.
    pub(crate) awaiting_child: bool,
}
