//! The resumable frames of a task's evaluation.
//!
//! A frame records one pending operation and the state that continues it. The evaluator keeps a
//! stack of frames: it advances the top frame, pushes a child frame when the operation begins a
//! nested construct, and resumes the parent with the child's outcome when that child completes.
//! A frame holds only node references, indices, block identities and the saved scoped data, so a
//! frame stack can be retained while a task waits.

use crate::ast;
use crate::env::Statuses;
use crate::event::Event;
use crate::exec::{PartialPipes, PendingStage};
use crate::expand::Expansion;
use crate::function::FunctionProperties;
use crate::io::{IoBufferfill, IoChain};
use crate::parse_execution::{ArgumentExpansion, AssignmentExpansion, EndExecutionReason};
use crate::parse_tree::{NodeRef, ParsedSourceRef};
use crate::parser::{BlockId, BlockType, ScopedData};
use crate::proc::Job;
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
    /// Return the parsed source this frame evaluates.
    pub(crate) fn parsed_source(&self) -> ParsedSourceRef {
        match self {
            Frame::JobList(frame) => frame.jobs.parsed_source_ref(),
            Frame::AndorJobList(frame) => frame.jobs.parsed_source_ref(),
            Frame::Conjunction(frame) => frame.conjunction.parsed_source_ref(),
            Frame::Statement(frame) => frame.statement.parsed_source_ref(),
            Frame::SimpleBlockJob(frame) => frame.job_node.parsed_source_ref(),
            Frame::FunctionCall(frame) => frame.props.func_node.parsed_source_ref(),
            Frame::Job(frame) => frame.parsed_source.clone(),
            Frame::Stage(frame) => frame.parsed_source.clone(),
            Frame::Begin(frame) => frame.contents.parsed_source_ref(),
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

    /// The block descriptors before the stage's own chain applied.
    pub(crate) block_io_before: Option<IoChain>,

    /// The node that was current before the stage started.
    pub(crate) node_before: Option<Option<NodeRef<ast::JobPipeline>>>,

    /// The scoped data before the stage started.
    pub(crate) scoped_data_before: Option<ScopedData>,

    /// The job group nested jobs reuse before the stage started.
    pub(crate) job_group_before: Option<Option<crate::proc::JobGroupRef>>,

    /// The capture a block or function stage writes into before its consumers run.
    pub(crate) output_bufferfill: Option<Arc<IoBufferfill>>,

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

/// An `eval` source, awaiting its command list.
#[derive(Clone)]
pub(crate) struct EvalFrame {
    /// The command list the eval source evaluates.
    pub(crate) jobs: NodeRef<ast::JobList>,

    /// The block type the source evaluates under.
    pub(crate) block_type: BlockType,

    /// The block pushed for the source.
    pub(crate) block_id: Option<BlockId>,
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
