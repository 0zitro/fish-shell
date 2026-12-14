//! Tasks: the evaluation a shell schedules, the store it reads and the identity the kernel uses.
//!
//! A task is one evaluation together with the variables, function definitions, current-directory
//! descriptor and descriptor table it reads. The session task reads the shell's store; a task
//! started from it reads a copy, so a write in one is invisible to the other. The table assigns
//! generation-checked identities, so the identity of a finished task does not denote a later task
//! in the same slot.

use crate::ast;
use crate::env::EnvStack;
use crate::event::EventHandler;
use crate::exec::StageOperation;
use crate::fd_ready_set::Readiness;
use crate::function::{FunctionProperties, FunctionStore};
use crate::io::{IoChain, IoClose, IoDataRef, IoFd, IoMode};
use crate::parse_tree::{NodeRef, ParsedSourceRef};
use crate::parser::{Block, BlockId, ScopedData};
use crate::prelude::*;
use crate::proc::{InternalJobId, JobGroupRef, Pid, SuspensionHandle, SuspensionRecord};
use crate::task_frame::FrameStack;
use fish_common::{ScopedCell, ScopedRefCell};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::os::raw::c_int;
use std::sync::Arc;

/// The lifecycle stage of a task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum TaskLifecycle {
    /// The task can continue and waits for the scheduler.
    Runnable,
    /// The evaluator runs the task.
    Running,
    /// The task waits for an event.
    Blocked,
    /// The task waits for a resume operation.
    Suspended,
    /// The task's command list has completed; no transition leaves this state.
    Finished,
}

/// The variables and function definitions a task reads.
pub(crate) struct TaskStore {
    variables: EnvStack,
    functions: FunctionStore,
}

impl TaskStore {
    /// Return the variables of this store.
    pub fn variables(&self) -> &EnvStack {
        &self.variables
    }

    /// Return the function definitions of this store.
    pub fn functions(&self) -> &FunctionStore {
        &self.functions
    }

    /// Return the function definitions for modification.
    pub fn functions_mut(&mut self) -> &mut FunctionStore {
        &mut self.functions
    }

    /// Return a copy for a task started from this store. The copy isolates variables and function
    /// definitions, and the task starts no process, so its `$last_pid` is empty.
    fn copy_for_task(&self) -> TaskStore {
        let variables = self.variables.copy_for_task(false);
        variables.set_last_pid(WString::new());
        TaskStore {
            variables,
            functions: self.functions.copy_for_task(),
        }
    }

    /// Return a store shared by a copied continuation: every variable scope and the function
    /// namespace are the same store, so a write either copy makes is visible to the other, while
    /// `$status` and the other per-process data remain the task's own.
    fn shared_view(&self) -> TaskStore {
        TaskStore {
            variables: self.variables.shared_view(),
            functions: self.functions.clone(),
        }
    }
}

/// The descriptors a task records, keyed by file descriptor.
///
/// Descriptors 0, 1 and 2 occupy fixed slots; every other descriptor is recorded in a vector
/// sorted by descriptor number. A table copy shares its entries until either side writes, and an
/// entry is an `Arc<OwnedFd>`, so a copy never duplicates a kernel descriptor. A descriptor the
/// table records as closed owns no descriptor; a stage launched from the table closes it.
#[derive(Clone, Default)]
pub(crate) struct DescriptorTable(Arc<DescriptorTableEntries>);

#[derive(Clone, Default)]
struct DescriptorTableEntries {
    standard: [Option<Arc<OwnedFd>>; 3],
    extra: Vec<(RawFd, Arc<OwnedFd>)>,
    closed: Vec<RawFd>,
}

/// What a descriptor context binds for one descriptor.
enum DescriptorBinding {
    /// The context owns this descriptor.
    Owned(Arc<OwnedFd>),
    /// The context leaves the descriptor at the shell's descriptor of this number.
    Shell(RawFd),
    /// The context closes the descriptor.
    Closed,
}

/// Return what `chain` binds for `fd`: the chain's redirections followed from `fd` down to a
/// descriptor it owns, a descriptor of the shell, or a close.
///
/// An in-memory destination is not a descriptor, so it binds nothing for a table.
fn chain_binding(chain: &IoChain, fd: RawFd) -> Option<DescriptorBinding> {
    let mut current = fd;
    for _ in 0..64 {
        let Some(io) = chain.io_for_fd(current) else {
            return Some(DescriptorBinding::Shell(current));
        };
        match io.io_mode() {
            IoMode::Close => return Some(DescriptorBinding::Closed),
            IoMode::BufferFill => return None,
            IoMode::Pipe | IoMode::File => {
                return Some(match io.shared_source_fd() {
                    Some(descriptor) => DescriptorBinding::Owned(descriptor),
                    None => DescriptorBinding::Shell(io.source_fd()),
                });
            }
            IoMode::Fd if io.source_fd() == current => {
                return Some(DescriptorBinding::Shell(current));
            }
            IoMode::Fd => current = io.source_fd(),
        }
    }
    Some(DescriptorBinding::Shell(fd))
}

impl DescriptorTable {
    /// Return the descriptor recorded for `fd`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn get(&self, fd: RawFd) -> Option<&Arc<OwnedFd>> {
        if (0..3).contains(&fd) {
            return self.0.standard[fd as usize].as_ref();
        }
        let index = self
            .0
            .extra
            .binary_search_by_key(&fd, |(recorded_fd, _)| *recorded_fd)
            .ok()?;
        Some(&self.0.extra[index].1)
    }

    /// Record `descriptor` for `fd`, replacing the record already present.
    pub fn insert(&mut self, fd: RawFd, descriptor: Arc<OwnedFd>) {
        let entries = Arc::make_mut(&mut self.0);
        entries.closed.retain(|recorded_fd| *recorded_fd != fd);
        if (0..3).contains(&fd) {
            entries.standard[fd as usize] = Some(descriptor);
            return;
        }
        match entries
            .extra
            .binary_search_by_key(&fd, |(recorded_fd, _)| *recorded_fd)
        {
            Ok(index) => entries.extra[index] = (fd, descriptor),
            Err(index) => entries.extra.insert(index, (fd, descriptor)),
        }
    }

    /// Remove the record for `fd`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn remove(&mut self, fd: RawFd) {
        let entries = Arc::make_mut(&mut self.0);
        entries.closed.retain(|recorded_fd| *recorded_fd != fd);
        if (0..3).contains(&fd) {
            entries.standard[fd as usize] = None;
            return;
        }
        if let Ok(index) = entries
            .extra
            .binary_search_by_key(&fd, |(recorded_fd, _)| *recorded_fd)
        {
            entries.extra.remove(index);
        }
    }

    /// Record `fd` as closed, replacing the descriptor already present.
    pub fn close(&mut self, fd: RawFd) {
        self.remove(fd);
        let entries = Arc::make_mut(&mut self.0);
        match entries.closed.binary_search(&fd) {
            Ok(_) => (),
            Err(index) => entries.closed.insert(index, fd),
        }
    }

    /// Append every (descriptor number, descriptor) pair this table records.
    pub fn entries(&self) -> impl Iterator<Item = (RawFd, &Arc<OwnedFd>)> + '_ {
        let standard = self
            .0
            .standard
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .as_ref()
                    .map(|descriptor| (index as RawFd, descriptor))
            });
        standard.chain(
            self.0
                .extra
                .iter()
                .map(|(fd, descriptor)| (*fd, descriptor)),
        )
    }

    /// Record the descriptors `chain` binds.
    ///
    /// The chain is a descriptor context: the descriptors a task inherits from the job that
    /// launched it, or the descriptors a resume supplies. A descriptor the chain owns is recorded
    /// as that descriptor, shared with the chain; a descriptor the chain leaves at its own number
    /// stops being recorded, so a stage launched from the table inherits the shell's; a descriptor
    /// the chain aliases to another shell descriptor is duplicated; a descriptor the chain closes
    /// is recorded as closed.
    pub fn record_from_chain(&mut self, chain: &IoChain) {
        for io in &chain.0 {
            let fd = io.fd();
            match chain_binding(chain, fd) {
                Some(DescriptorBinding::Owned(descriptor)) => self.insert(fd, descriptor),
                Some(DescriptorBinding::Shell(source)) if source == fd => self.remove(fd),
                Some(DescriptorBinding::Shell(source)) => {
                    // SAFETY: `dup` only reads the descriptor table; a descriptor the chain names
                    // but the shell has closed makes `dup` fail without dereferencing anything.
                    let source = unsafe { BorrowedFd::borrow_raw(source) };
                    match nix::unistd::dup(source) {
                        Ok(descriptor) => self.insert(fd, Arc::new(descriptor)),
                        Err(_) => self.remove(fd),
                    }
                }
                Some(DescriptorBinding::Closed) => self.close(fd),
                // An in-memory destination is part of the context, not of the task's descriptors.
                None => (),
            }
        }
    }

    /// Return a chain that redirects every recorded descriptor to its source descriptor, so a
    /// process stage inherits the table without duplicating its descriptors.
    pub fn to_io_chain(&self) -> IoChain {
        let mut chain = IoChain::new();
        for (fd, descriptor) in self.entries() {
            let source_fd = descriptor.as_raw_fd();
            if source_fd != fd {
                chain.push(Arc::new(IoFd::new(fd, source_fd)));
            }
        }
        for fd in &self.0.closed {
            chain.push(Arc::new(IoClose::new(*fd)));
        }
        chain
    }
}

/// The descriptors recorded for a task: its current-directory descriptor and its descriptor table.
pub(crate) struct TaskDescriptors {
    /// The descriptor of the task's current directory.
    cwd_fd: Option<Arc<OwnedFd>>,
    /// The descriptors the task records by number.
    descriptor_table: DescriptorTable,
    /// The table the task records while it runs a resumption segment.
    ///
    /// A task's descriptor table is durable and survives every stop. A resumption supplies the
    /// descriptors its segment writes through; those belong to the resuming command, so the task keeps
    /// the table it had and returns to it when the segment ends, at the task's next suspension or its
    /// finish. Entries the segment records over the durable table thus end with the segment.
    segment_table: Option<DescriptorTable>,
}

impl TaskDescriptors {
    /// Record the descriptors `chain` lends the task for the segment it is about to run.
    pub(crate) fn lend_segment(&mut self, chain: &IoChain) {
        assert!(
            self.segment_table.is_none(),
            "a task drives one lent segment at a time"
        );
        self.segment_table = Some(self.descriptor_table.clone());
        self.descriptor_table.record_from_chain(chain);
    }

    /// Return to the task's own descriptors: the segment ends when the task parks or finishes.
    pub(crate) fn end_segment(&mut self) {
        if let Some(table) = self.segment_table.take() {
            self.descriptor_table = table;
        }
    }

    /// Return the descriptor of the task's current directory.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn cwd_fd(&self) -> Option<&Arc<OwnedFd>> {
        self.cwd_fd.as_ref()
    }

    /// Record the descriptor of the task's current directory.
    pub fn set_cwd_fd(&mut self, cwd_fd: Arc<OwnedFd>) {
        self.cwd_fd = Some(cwd_fd);
    }

    /// Return the task's descriptor table.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn descriptor_table(&self) -> &DescriptorTable {
        &self.descriptor_table
    }

    /// Return the task's descriptor table for modification.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn descriptor_table_mut(&mut self) -> &mut DescriptorTable {
        &mut self.descriptor_table
    }

    /// Return a copy for a task started from this one; descriptors are shared until a write.
    fn copy_for_task(&self) -> TaskDescriptors {
        TaskDescriptors {
            cwd_fd: self.cwd_fd.clone(),
            descriptor_table: self.descriptor_table.clone(),
            segment_table: None,
        }
    }
}

/// Where the result of a command is written.
///
/// A command that feeds a downstream stage writes its result into that stage's pipe; every other
/// command writes it into the enclosing evaluation's output.
#[derive(Clone)]
pub(crate) enum PipelineResultDestination {
    /// The pipe whose reader is the stage after the command.
    Pipe(Arc<OwnedFd>),
    /// The descriptors of the enclosing evaluation.
    Enclosing(IoChain),
}

/// The job stage a scheduled task evaluates.
#[derive(Clone)]
pub(crate) struct StageTask {
    /// The descriptors the task inherits from the job that launched it.
    pub(crate) base_io: IoChain,

    /// The redirections the stage's own command applies over the inherited descriptors.
    pub(crate) evaluation_io: IoChain,

    /// The job whose stage this task is.
    pub(crate) job: InternalJobId,

    /// The job's process group, which the stage's child jobs reuse.
    pub(crate) job_group: Option<JobGroupRef>,

    /// Where the stage's pipeline result goes.
    pub(crate) pipeline_result_destination: PipelineResultDestination,

    /// The variable assignments the stage applies while it evaluates.
    pub(crate) variable_assignments: Vec<crate::proc::ConcreteAssignment>,

    /// The parsed source the stage's frames were built from.
    pub(crate) parsed_source: ParsedSourceRef,

    /// Whether the stage writes the starting task's variables rather than a copy of them.
    pub(crate) shares_variables: bool,
}

/// One evaluation the shell schedules, with the store and directories it reads.
pub(crate) struct Task {
    store: TaskStore,
    descriptors: TaskDescriptors,
    frames: FrameStack,
    lifecycle: TaskLifecycle,
    stage: Option<StageTask>,
    blocks: Vec<Block>,
    assignment_block: Option<BlockId>,
    event_handlers: Vec<Arc<EventHandler>>,
    /// The blocking operations the task's stages are completing, innermost last.
    ///
    /// A nested evaluation may begin its own stage operations while an enclosing stage is blocked:
    /// an event handler started from the process cleanup runs as a nested evaluation and writes
    /// through its own operation. The enclosing operation resumes when the nested one completes.
    operations: Vec<StageOperation>,
    completion_status: Option<c_int>,
    /// The command counter before the `eval` source the task's stage requested ran.
    ///
    /// The stage that requested the source reports an empty source's status.
    eval_source_exec_count: Option<u64>,
    suspension_request: Option<Arc<crate::proc::SuspensionRecord>>,
    /// The words a resume delivers to the task's suspended stage, until that stage's next step.
    delivered_values: Option<Vec<WString>>,
    /// What remains of a resumed stage whose command completed before the task stopped: after any
    /// evaluation the resumption inserts, deliver the words to the stage's pipeline result
    /// destination and finish the stage.
    pending_stage_delivery: Option<PipelineResultDestination>,
    /// The handle that names this task's current state, and the record it denotes.
    identity: Option<(SuspensionHandle, Arc<SuspensionRecord>)>,
    /// The block descriptors the task's evaluation writes through over its recorded descriptors.
    ///
    /// The task's descriptors are its table; this chain holds only the redirections the evaluation
    /// itself applies. A job launch composes the two, so a resume that replaces the table reaches
    /// every later statement while the evaluation's own redirections stay.
    block_io: IoChain,
    /// The destinations a resumption lent the task's evaluation context.
    ///
    /// The resuming command supplies the destinations its segment writes through, and those belong to
    /// that command. They are appended to the evaluation context for the segment's duration and
    /// removed when the segment ends, so captures and redirections the segment builds are composed
    /// over them and a destination's kind — including an in-memory destination's element separation —
    /// is preserved.
    segment_context: Option<Vec<IoDataRef>>,
    /// The number of context entries the task inherited when it was created.
    ///
    /// A resumption's destinations are composed at that position, so the captures a segment builds
    /// over its inherited context override them while inherited destinations stay beneath them.
    inherited_context_len: usize,
    /// The job group nested jobs reuse.
    job_group: Option<JobGroupRef>,
    /// The scoped evaluation data of this task's evaluation.
    scoped_data: ScopedCell<ScopedData>,
    /// The pipeline node this task is evaluating.
    current_node: ScopedRefCell<Option<NodeRef<ast::JobPipeline>>>,
    /// The suspension a `resume --eval` peeks: the task's retained continuation whose slot the
    /// source's own suspension replaces.
    cursor_eval: Option<Arc<SuspensionRecord>>,
}

impl Task {
    /// Return a task that reads the shell's store.
    pub fn session(variables: EnvStack, cwd_fd: Option<Arc<OwnedFd>>) -> Task {
        Task {
            store: TaskStore {
                variables,
                functions: FunctionStore::shell(),
            },
            descriptors: TaskDescriptors {
                cwd_fd,
                descriptor_table: DescriptorTable::default(),
                segment_table: None,
            },
            frames: FrameStack::new(),
            lifecycle: TaskLifecycle::Runnable,
            stage: None,
            blocks: Vec::new(),
            assignment_block: None,
            event_handlers: Vec::new(),
            operations: Vec::new(),
            completion_status: None,
            eval_source_exec_count: None,
            suspension_request: None,
            delivered_values: None,
            pending_stage_delivery: None,
            identity: None,
            block_io: IoChain::new(),
            segment_context: None,
            inherited_context_len: 0,
            job_group: None,
            scoped_data: ScopedCell::new(ScopedData::default()),
            current_node: ScopedRefCell::new(None),
            cursor_eval: None,
        }
    }

    /// Return the task that records a detached process's completion.
    ///
    /// The process's evaluations are its roots; when they finish, the process still fires its
    /// completion events, and their handlers read the store the evaluation wrote.
    pub fn completion_session(source: &Task) -> Task {
        Task {
            store: source.store.shared_view(),
            descriptors: source.descriptors.copy_for_task(),
            frames: FrameStack::new(),
            lifecycle: TaskLifecycle::Running,
            stage: None,
            blocks: source.blocks.clone(),
            assignment_block: None,
            event_handlers: Vec::new(),
            operations: Vec::new(),
            completion_status: source.completion_status,
            eval_source_exec_count: None,
            suspension_request: None,
            delivered_values: None,
            pending_stage_delivery: None,
            identity: None,
            block_io: IoChain::new(),
            segment_context: None,
            inherited_context_len: 0,
            job_group: None,
            scoped_data: ScopedCell::new(source.scoped_data.get()),
            current_node: ScopedRefCell::new(None),
            cursor_eval: None,
        }
    }

    /// Return a task started from this one: a copy of its store, descriptors and blocks.
    pub fn start_from(&self) -> Task {
        Task {
            store: self.store.copy_for_task(),
            descriptors: self.descriptors.copy_for_task(),
            frames: FrameStack::new(),
            lifecycle: TaskLifecycle::Runnable,
            stage: None,
            blocks: self.blocks.clone(),
            assignment_block: None,
            event_handlers: Vec::new(),
            operations: Vec::new(),
            completion_status: None,
            eval_source_exec_count: None,
            suspension_request: None,
            delivered_values: None,
            pending_stage_delivery: None,
            identity: None,
            block_io: self.block_io.clone(),
            segment_context: None,
            inherited_context_len: 0,
            job_group: self.job_group.clone(),
            scoped_data: ScopedCell::new(self.scoped_data.get()),
            current_node: ScopedRefCell::new(self.current_node.borrow().clone()),
            cursor_eval: None,
        }
    }

    /// Return a task that continues `self`'s retained evaluation: the frames and task-local data are
    /// copied, while the store, function namespace, job table and suspensions are shared.
    ///
    /// A copy is made only at a suspension point, where no stage operation is in flight; the
    /// operations of a running task are not part of a continuation.
    pub fn copy_for_continuation(&self) -> Task {
        debug_assert!(
            self.operations.is_empty(),
            "a continuation holds no in-flight stage operation"
        );
        Task {
            store: self.store.shared_view(),
            descriptors: self.descriptors.copy_for_task(),
            frames: self.frames.clone(),
            lifecycle: TaskLifecycle::Suspended,
            stage: self.stage.clone(),
            blocks: self.blocks.clone(),
            assignment_block: self.assignment_block,
            event_handlers: self.event_handlers.clone(),
            operations: Vec::new(),
            completion_status: self.completion_status,
            eval_source_exec_count: self.eval_source_exec_count,
            suspension_request: None,
            delivered_values: self.delivered_values.clone(),
            pending_stage_delivery: self.pending_stage_delivery.clone(),
            identity: None,
            block_io: self.block_io.clone(),
            segment_context: None,
            inherited_context_len: 0,
            job_group: self.job_group.clone(),
            scoped_data: ScopedCell::new(self.scoped_data.get()),
            current_node: ScopedRefCell::new(self.current_node.borrow().clone()),
            cursor_eval: None,
        }
    }

    /// Record the suspension a `resume --eval` peeks at this task's cursor.
    pub fn set_cursor_eval(&mut self, suspension: Arc<SuspensionRecord>) {
        let previous = self.cursor_eval.replace(suspension);
        assert!(previous.is_none(), "a task peeks one suspension");
    }

    /// Take the suspension a `resume --eval` peeks at this task's cursor.
    pub fn take_cursor_eval(&mut self) -> Option<Arc<SuspensionRecord>> {
        self.cursor_eval.take()
    }

    /// Record the status at which the task's evaluation finishes.
    pub fn set_completion_status(&mut self, status: c_int) {
        self.completion_status = Some(status);
    }

    /// Return the status at which the task's evaluation finishes.
    pub fn completion_status(&self) -> Option<c_int> {
        self.completion_status
    }

    /// Record the command counter before the `eval` source the task's stage requested ran.
    pub fn set_eval_source_exec_count(&mut self, exec_count: u64) {
        self.eval_source_exec_count = Some(exec_count);
    }

    /// Take the command counter before the `eval` source the task's stage requested ran.
    pub fn take_eval_source_exec_count(&mut self) -> Option<u64> {
        self.eval_source_exec_count.take()
    }

    /// Return whether the task's stage has a blocking operation left to complete.
    pub fn has_operation(&self) -> bool {
        !self.operations.is_empty()
    }

    /// Return how many blocking operations the task's stages record.
    pub fn operation_count(&self) -> usize {
        self.operations.len()
    }

    /// Record the blocking operation the task's stage is completing.
    pub fn set_operation(&mut self, operation: StageOperation) {
        self.operations.push(operation);
    }

    /// Take the blocking operation the task's stage is completing.
    pub fn take_operation(&mut self) -> Option<StageOperation> {
        self.operations.pop()
    }

    /// Return this task's block stack.
    pub fn blocks(&self) -> &Vec<Block> {
        &self.blocks
    }

    /// Return this task's block stack for modification.
    pub fn blocks_mut(&mut self) -> &mut Vec<Block> {
        &mut self.blocks
    }

    /// Record an event handler the task registers.
    pub fn record_event_handler(&mut self, handler: Arc<EventHandler>) {
        self.event_handlers.push(handler);
    }

    /// Take the event handlers the task registered.
    pub fn take_event_handlers(&mut self) -> Vec<Arc<EventHandler>> {
        std::mem::take(&mut self.event_handlers)
    }

    /// Return the store this task reads.
    pub fn store(&self) -> &TaskStore {
        &self.store
    }

    /// Return the store this task reads for modification.
    pub fn store_mut(&mut self) -> &mut TaskStore {
        &mut self.store
    }

    /// Return the descriptors recorded for this task.
    pub fn descriptors(&self) -> &TaskDescriptors {
        &self.descriptors
    }

    /// Return the descriptors recorded for this task for modification.
    pub fn descriptors_mut(&mut self) -> &mut TaskDescriptors {
        &mut self.descriptors
    }

    /// Return this task's stack of evaluation frames.
    pub fn frames(&self) -> &FrameStack {
        &self.frames
    }

    /// Return this task's stack of evaluation frames.
    pub fn frames_mut(&mut self) -> &mut FrameStack {
        &mut self.frames
    }

    /// Return the block descriptors the task's evaluation writes through.
    pub fn block_io(&self) -> &IoChain {
        &self.block_io
    }

    /// Return the job group nested jobs reuse.
    pub fn job_group(&self) -> Option<&JobGroupRef> {
        self.job_group.as_ref()
    }

    /// Record the block descriptors and job group the task's evaluation writes through.
    ///
    /// A frame that changes either records the previous value for completion restore and updates
    /// the task, so a suspension retains the context its continuation reads.
    pub fn set_evaluation_context(&mut self, block_io: IoChain, job_group: Option<JobGroupRef>) {
        self.block_io = block_io;
        self.job_group = job_group;
    }

    /// Record the destinations the segment `chain` lends: the resuming command's context over the
    /// task's own.
    ///
    /// Record the number of context entries the task inherits at creation.
    pub fn set_inherited_context_len(&mut self, len: usize) {
        self.inherited_context_len = len;
    }

    /// Return the number of context entries the task inherited at creation.
    pub fn inherited_context_len(&self) -> usize {
        self.inherited_context_len
    }

    /// Record the destinations the segment `chain` lends: the resuming command's context over the
    /// task's own.
    ///
    /// The whole chain is lent, so an in-memory destination, which is not a descriptor, is present in
    /// the evaluation context and keeps the element separation its writer states. It is composed at
    /// the inherited context, so captures the segment builds stay over it.
    pub fn lend_segment_context(&mut self, chain: &IoChain) {
        assert!(
            self.segment_context.is_none(),
            "a task drives one lent segment at a time"
        );
        if chain.0.is_empty() {
            return;
        }
        let index = self.inherited_context_len.min(self.block_io.0.len());
        let mut lent = Vec::with_capacity(chain.0.len());
        for io in chain.0.iter().rev() {
            self.block_io.0.insert(index, Arc::clone(io));
            lent.push(Arc::clone(io));
        }
        self.segment_context = Some(lent);
    }

    /// Return the destinations a resumption lent the task's evaluation, while the segment runs.
    pub fn segment_destinations(&self) -> Vec<IoDataRef> {
        self.segment_context.clone().unwrap_or_default()
    }

    /// Remove the destinations the segment lent, including from the frames that retained them.
    pub fn end_segment_context(&mut self) {
        let Some(lent) = self.segment_context.take() else {
            return;
        };
        let scrub = |chain: &mut IoChain| {
            chain
                .0
                .retain(|io| !lent.iter().any(|lent| Arc::ptr_eq(lent, io)));
        };
        scrub(&mut self.block_io);
        for frame in self.frames.iter_mut() {
            frame.forget_segment_destinations(&lent);
        }
    }

    /// Return the scoped evaluation data of this task's evaluation.
    pub fn scoped_data(&self) -> &ScopedCell<ScopedData> {
        &self.scoped_data
    }

    /// Return the pipeline node this task is evaluating.
    pub fn current_node(&self) -> &ScopedRefCell<Option<NodeRef<ast::JobPipeline>>> {
        &self.current_node
    }

    /// Return the variables and function definitions a pipeline stage task reads.
    ///
    /// A stage of a foreground pipeline writes the variables of the task that evaluates the
    /// pipeline, so its variable scopes are the starting task's scopes rather than a copy.
    pub fn start_sharing_variables(&self) -> Task {
        let task = Task {
            store: TaskStore {
                variables: self.store.variables.create_child(false),
                functions: self.store.functions.copy_for_task(),
            },
            descriptors: self.descriptors.copy_for_task(),
            frames: FrameStack::new(),
            lifecycle: TaskLifecycle::Runnable,
            stage: None,
            blocks: self.blocks.clone(),
            assignment_block: None,
            event_handlers: Vec::new(),
            operations: Vec::new(),
            completion_status: None,
            eval_source_exec_count: None,
            suspension_request: None,
            delivered_values: None,
            pending_stage_delivery: None,
            identity: None,
            block_io: self.block_io.clone(),
            segment_context: None,
            inherited_context_len: 0,
            job_group: self.job_group.clone(),
            scoped_data: ScopedCell::new(self.scoped_data.get()),
            current_node: ScopedRefCell::new(self.current_node.borrow().clone()),
            cursor_eval: None,
        };
        task.store.variables.set_last_pid(WString::new());
        task
    }

    /// Return the job stage this task evaluates.
    pub fn stage(&self) -> Option<&StageTask> {
        self.stage.as_ref()
    }

    /// Return the block that holds the stage's variable assignments.
    pub fn assignment_block(&self) -> Option<BlockId> {
        self.assignment_block
    }

    /// Record the block that holds the stage's variable assignments.
    pub fn set_assignment_block(&mut self, assignment_block: BlockId) {
        self.assignment_block = Some(assignment_block);
    }

    /// Take the block that holds the stage's variable assignments.
    pub fn take_assignment_block(&mut self) -> Option<BlockId> {
        self.assignment_block.take()
    }

    /// Record the job stage this task evaluates.
    pub fn set_stage(&mut self, stage: StageTask) {
        self.stage = Some(stage);
    }

    /// Remove and return the job stage this task evaluates.
    pub fn take_stage(&mut self) -> Option<StageTask> {
        self.stage.take()
    }

    /// Record the handle and record that name this task's current state.
    pub fn set_identity(&mut self, handle: SuspensionHandle, record: Arc<SuspensionRecord>) {
        let previous = self.identity.replace((handle, record));
        assert!(previous.is_none(), "a task has one handle identity");
    }

    /// Return the handle that names this task's current state.
    pub fn identity_handle(&self) -> Option<SuspensionHandle> {
        self.identity.as_ref().map(|(handle, _)| *handle)
    }

    /// Return the suspension record the task's handle denotes.
    pub fn identity_record(&self) -> Option<&Arc<SuspensionRecord>> {
        self.identity.as_ref().map(|(_, record)| record)
    }

    /// Take the handle and record that name this task.
    pub fn take_identity(&mut self) -> Option<(SuspensionHandle, Arc<SuspensionRecord>)> {
        self.identity.take()
    }

    /// Record the suspension the task's evaluation requests once its current stage completes.
    pub fn request_suspension(&mut self, suspension: Arc<crate::proc::SuspensionRecord>) {
        let previous = self.suspension_request.replace(suspension);
        assert!(
            previous.is_none(),
            "a task requests one suspension at a time"
        );
    }

    /// Take the suspension the task's evaluation requested.
    pub fn take_suspension_request(&mut self) -> Option<Arc<crate::proc::SuspensionRecord>> {
        self.suspension_request.take()
    }

    /// Return whether the task's evaluation requested a suspension.
    pub fn has_suspension_request(&self) -> bool {
        self.suspension_request.is_some()
    }

    /// Record the words a resume delivers to the task's suspended stage.
    pub fn set_delivered_values(&mut self, values: Vec<WString>) {
        let previous = self.delivered_values.replace(values);
        assert!(previous.is_none(), "a task has one delivery slot");
    }

    /// Take the words a resume delivered to the task's suspended stage.
    pub fn take_delivered_values(&mut self) -> Option<Vec<WString>> {
        self.delivered_values.take()
    }

    /// Record what remains of a stage that completed before the task stopped.
    pub fn set_pending_stage_delivery(&mut self, destination: PipelineResultDestination) {
        let previous = self.pending_stage_delivery.replace(destination);
        assert!(previous.is_none(), "a task has one pending stage delivery");
    }

    /// Take what remains of a stage that completed before the task stopped.
    pub fn take_pending_stage_delivery(&mut self) -> Option<PipelineResultDestination> {
        self.pending_stage_delivery.take()
    }

    /// Return this task's lifecycle stage.
    pub fn lifecycle(&self) -> TaskLifecycle {
        self.lifecycle
    }

    /// Move this task to `next` and return whether the move is legal.
    ///
    /// `Finished` is final: no transition leaves it.
    /// A running task is never queued, so `Running` does not move to `Runnable`.
    pub fn transition_lifecycle_to(&mut self, next: TaskLifecycle) -> bool {
        if self.lifecycle == TaskLifecycle::Finished
            || (self.lifecycle == TaskLifecycle::Running && next == TaskLifecycle::Runnable)
        {
            return false;
        }
        self.lifecycle = next;
        if matches!(next, TaskLifecycle::Suspended | TaskLifecycle::Finished) {
            // A task that parks or finishes returns what a resumption lent it: the descriptors and the
            // in-memory destinations belong to the command that started the segment, not to this
            // task's retained state, so a consumer of that command's output sees its end when the
            // command returns.
            self.descriptors.end_segment();
            self.end_segment_context();
        }
        true
    }
}

/// One descriptor event a blocked task waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DescriptorWait {
    /// The descriptor to watch.
    pub(crate) fd: RawFd,
    /// The readiness the descriptor is watched for.
    pub(crate) readiness: Readiness,
}

/// One condition a blocked task waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitCondition {
    /// The job `InternalJobId` completes or is stopped.
    Job(InternalJobId),
    /// The job `InternalJobId` completes or reaches a task suspension point.
    JobPoint(InternalJobId),
    /// The task `TaskId` reaches a suspension point or finishes.
    TaskPoint(TaskId),
    /// The child process `Pid` completes and records its status.
    Child(Pid),
    /// The job `InternalJobId` is foregrounded, so a terminal read can consume its input.
    TerminalRead(InternalJobId),
    /// The descriptor has the readiness.
    Descriptor(DescriptorWait),
}

/// The conditions a blocked task waits for; the task wakes when any of them is satisfied.
///
/// A task that moves several recorded descriptors waits for whichever of their events happens
/// first, and a task that moves a recorded stream also waits for the producing job to stop, so its
/// wait is a set of conditions rather than one event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WaitReason(Vec<WaitCondition>);

impl WaitReason {
    /// Return a wait for one condition.
    fn one(condition: WaitCondition) -> WaitReason {
        WaitReason(vec![condition])
    }

    /// Return the wait for the job `job` stopping or completing.
    pub(crate) fn job(job: InternalJobId) -> WaitReason {
        Self::one(WaitCondition::Job(job))
    }

    /// Return the wait for the job `job` being foregrounded.
    pub(crate) fn terminal_read(job: InternalJobId) -> WaitReason {
        Self::one(WaitCondition::TerminalRead(job))
    }

    /// Return the wait for `fd` becoming readable.
    pub(crate) fn readable(fd: RawFd) -> WaitReason {
        Self::one(WaitCondition::Descriptor(DescriptorWait {
            fd,
            readiness: Readiness::Readable,
        }))
    }

    /// Return the wait for `fd` becoming writable.
    pub(crate) fn writable(fd: RawFd) -> WaitReason {
        Self::one(WaitCondition::Descriptor(DescriptorWait {
            fd,
            readiness: Readiness::Writable,
        }))
    }

    /// Return every condition this wait covers.
    pub(crate) fn conditions(&self) -> &[WaitCondition] {
        &self.0
    }

    /// Return the wait for the conditions `conditions`.
    pub(crate) fn composed(conditions: Vec<WaitCondition>) -> WaitReason {
        WaitReason(conditions)
    }
}

/// The tasks that can run, and the event each blocked task waits for.
pub(crate) struct Scheduler {
    runnable: VecDeque<TaskId>,
    blocked: HashMap<TaskId, WaitReason>,
}

impl Scheduler {
    /// Return a scheduler with no runnable and no blocked task.
    pub fn new() -> Scheduler {
        Scheduler {
            runnable: VecDeque::new(),
            blocked: HashMap::new(),
        }
    }

    /// Record `id` as runnable.
    pub fn push(&mut self, id: TaskId) {
        self.runnable.push_back(id);
    }

    /// Record `id` as the next runnable task.
    pub fn push_front(&mut self, id: TaskId) {
        self.runnable.push_front(id);
    }

    /// Return the next runnable task.
    pub fn pop(&mut self) -> Option<TaskId> {
        self.runnable.pop_front()
    }

    /// Return whether a runnable task is recorded.
    pub fn has_runnable(&self) -> bool {
        !self.runnable.is_empty()
    }

    /// Record that `id` waits for `reason`.
    pub fn block(&mut self, id: TaskId, reason: WaitReason) {
        self.blocked.insert(id, reason);
    }

    /// Make `id` runnable and forget its wait.
    pub fn wake(&mut self, id: TaskId) {
        if self.blocked.remove(&id).is_some() {
            self.runnable.push_back(id);
        }
    }

    /// Forget the wait `id` records without making it runnable.
    pub fn forget(&mut self, id: TaskId) {
        self.blocked.remove(&id);
    }

    /// Return the wait `id` records.
    pub fn reason(&self, id: TaskId) -> Option<&WaitReason> {
        self.blocked.get(&id)
    }

    /// Return every blocked task and its wait.
    pub fn blocked(&self) -> impl Iterator<Item = (TaskId, &WaitReason)> + '_ {
        self.blocked.iter().map(|(id, reason)| (*id, reason))
    }

    /// Keep only the runnable and blocked tasks the predicate accepts.
    pub fn retain(&mut self, keep: impl Fn(TaskId) -> bool) {
        self.runnable.retain(|id| keep(*id));
        self.blocked.retain(|id, _| keep(*id));
    }
}

/// The identity of one task. A slot's generation changes when the slot is reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct TaskId {
    index: u32,
    generation: u32,
}

#[cfg(test)]
impl TaskId {
    /// Return an identity for a task a test records without a task table.
    ///
    /// A table issues the same shape (`index` and `generation`), so a test states a reachable
    /// identity, not an impossible one.
    pub(crate) fn test_identity(index: u32, generation: u32) -> TaskId {
        TaskId { index, generation }
    }
}

/// One slot of the task table, with the generation of the task recorded in it.
struct TaskSlot {
    generation: u32,
    task: Option<Task>,
}

/// The tasks the shell records, addressed by generation-checked identity.
pub(crate) struct TaskTable {
    slots: Vec<TaskSlot>,
    free: Vec<u32>,
}

impl TaskTable {
    /// Return a table that records `session`, together with the session task's identity.
    pub fn new(session: Task) -> (TaskTable, TaskId) {
        let mut table = TaskTable {
            slots: Vec::new(),
            free: Vec::new(),
        };
        let session_id = table.insert(session);
        (table, session_id)
    }

    /// Insert `task` and return its identity.
    pub fn insert(&mut self, task: Task) -> TaskId {
        let index = match self.free.pop() {
            Some(index) => {
                self.slots[index as usize].generation += 1;
                index
            }
            None => {
                let index = u32::try_from(self.slots.len()).expect("a task slot index fits u32");
                self.slots.push(TaskSlot {
                    generation: 1,
                    task: None,
                });
                index
            }
        };
        let slot = &mut self.slots[index as usize];
        slot.task = Some(task);
        TaskId {
            index,
            generation: slot.generation,
        }
    }

    /// Return the task `id` denotes, or `None` when the identity is stale.
    pub fn get(&self, id: TaskId) -> Option<&Task> {
        let slot = self.slots.get(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        slot.task.as_ref()
    }

    /// Return the identity of every recorded task.
    pub fn ids(&self) -> impl Iterator<Item = TaskId> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.task.is_some())
            .map(|(index, slot)| TaskId {
                index: u32::try_from(index).expect("a task slot index fits u32"),
                generation: slot.generation,
            })
    }

    /// Return the task `id` denotes for modification, or `None` when the identity is stale.
    pub fn get_mut(&mut self, id: TaskId) -> Option<&mut Task> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        slot.task.as_mut()
    }

    /// Add shell-wide definitions to every task's function frame.
    pub fn add_task_function_definitions(
        &mut self,
        definitions: &[(WString, Arc<FunctionProperties>)],
    ) {
        for slot in &mut self.slots {
            if let Some(task) = slot.task.as_mut() {
                task.store_mut().functions.add_task_definitions(definitions);
            }
        }
    }

    /// Remove the task `id` denotes, returning it. A later insertion may reuse the slot.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn remove(&mut self, id: TaskId) -> Option<Task> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        let task = slot.task.take();
        if task.is_some() {
            self.free.push(id.index);
        }
        task
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DescriptorTable, DescriptorWait, Scheduler, Task, TaskId, TaskLifecycle, TaskTable,
        WaitCondition, WaitReason,
    };
    use crate::env::{EnvMode, EnvSetMode, EnvStack, Environment as _};
    use crate::fd_ready_set::Readiness;
    use crate::fds::make_autoclose_pipes;
    use crate::io::{IoChain, IoClose, IoFd, IoMode, IoPipe};
    use crate::proc::InternalJobId;
    use crate::tests::prelude::*;
    use fish_widestring::L;
    use std::os::fd::AsRawFd as _;
    use std::sync::Arc;

    /// Return a task identity that no table records.
    fn task_id(index: u32) -> TaskId {
        TaskId {
            index,
            generation: 1,
        }
    }

    #[test]
    fn test_wait_reason_is_a_condition_set() {
        let descriptor = DescriptorWait {
            fd: 3,
            readiness: Readiness::Readable,
        };
        let reason = WaitReason::composed(vec![
            WaitCondition::Descriptor(descriptor),
            WaitCondition::Descriptor(DescriptorWait {
                fd: 5,
                readiness: Readiness::Writable,
            }),
        ]);
        assert_eq!(
            reason.conditions(),
            &[
                WaitCondition::Descriptor(descriptor),
                WaitCondition::Descriptor(DescriptorWait {
                    fd: 5,
                    readiness: Readiness::Writable,
                }),
            ]
        );

        let job = InternalJobId::default();
        assert_eq!(
            WaitReason::readable(7).conditions(),
            &[WaitCondition::Descriptor(DescriptorWait {
                fd: 7,
                readiness: Readiness::Readable,
            })]
        );
        assert_eq!(
            WaitReason::writable(9).conditions(),
            &[WaitCondition::Descriptor(DescriptorWait {
                fd: 9,
                readiness: Readiness::Writable,
            })]
        );
        assert_eq!(
            WaitReason::job(job).conditions(),
            &[WaitCondition::Job(job)]
        );
        assert_eq!(
            WaitReason::terminal_read(job).conditions(),
            &[WaitCondition::TerminalRead(job)]
        );
    }

    #[test]
    #[serial]
    fn test_task_records_operations_as_a_stack() {
        test_init();
        let mut parser = TestParser::new();
        let task_id = parser.create_task();
        let task = parser.task_mut(task_id).expect("the started task");

        fn write_operation(status: libc::c_int) -> crate::exec::StageOperation {
            crate::exec::StageOperation::Write(crate::exec::TaskWriteOperation {
                transfers: Vec::new(),
                current: 0,
                status: Some(status),
            })
        }

        assert!(!task.has_operation());
        assert_eq!(task.operation_count(), 0);
        task.set_operation(write_operation(1));
        task.set_operation(write_operation(2));
        assert!(task.has_operation());
        assert_eq!(task.operation_count(), 2);

        // The innermost operation is the one that completes first.
        match task.take_operation() {
            Some(crate::exec::StageOperation::Write(write)) => {
                assert_eq!(write.status, Some(2), "the innermost operation");
            }
            _ => panic!("the innermost operation is the second write"),
        }
        assert_eq!(task.operation_count(), 1);
        match task.take_operation() {
            Some(crate::exec::StageOperation::Write(write)) => {
                assert_eq!(write.status, Some(1), "the enclosing operation");
            }
            _ => panic!("the enclosing operation is the first write"),
        }
        assert!(!task.has_operation());
        assert!(task.take_operation().is_none());
    }

    #[test]
    fn test_scheduler_blocks_wakes_and_forgets_one_task() {
        let first = task_id(1);
        let second = task_id(2);
        let mut scheduler = Scheduler::new();
        assert!(!scheduler.has_runnable());
        assert!(scheduler.reason(first).is_none());

        let reason = WaitReason::readable(3);
        scheduler.block(first, reason.clone());
        assert_eq!(scheduler.reason(first), Some(&reason));
        assert_eq!(scheduler.blocked().count(), 1);

        scheduler.wake(first);
        assert!(scheduler.reason(first).is_none(), "a wake clears the wait");
        assert_eq!(
            scheduler.pop(),
            Some(first),
            "a wake makes the task runnable"
        );
        assert_eq!(scheduler.blocked().count(), 0);

        // A second wake of an unblocked task records nothing.
        scheduler.wake(first);
        assert!(!scheduler.has_runnable());

        // Forgetting a wait does not make the task runnable.
        scheduler.block(second, WaitReason::writable(5));
        scheduler.forget(second);
        assert!(scheduler.reason(second).is_none());
        assert!(!scheduler.has_runnable());
    }

    #[test]
    #[serial]
    fn test_started_task_isolates_store_and_clears_last_pid() {
        test_init();
        let mut parser = TestParser::new();
        parser.vars().set_one(
            L!("task_probe"),
            EnvSetMode::default(),
            L!("parent").to_owned(),
        );
        parser.vars().set_one(
            L!("last_pid"),
            EnvSetMode::new(EnvMode::GLOBAL, false),
            L!("123").to_owned(),
        );
        let _ = parser.eval(
            L!("function task_probe_function; echo parent; end"),
            &IoChain::new(),
        );

        let task_id = parser.create_task();
        let task = parser.task(task_id).expect("the started task");
        let task_vars = task.store().variables();

        assert_eq!(
            task_vars.get(L!("task_probe")).unwrap().as_string(),
            L!("parent")
        );
        assert!(
            task.store()
                .functions()
                .get_props(L!("task_probe_function"))
                .is_some()
        );
        assert!(task_vars.get(L!("last_pid")).unwrap().is_empty());
        assert_eq!(
            parser.vars().get(L!("last_pid")).unwrap().as_string(),
            L!("123")
        );

        // A write in the task is invisible to the session task.
        task_vars.set_one(
            L!("task_probe"),
            EnvSetMode::default(),
            L!("task").to_owned(),
        );
        assert_eq!(
            parser.vars().get(L!("task_probe")).unwrap().as_string(),
            L!("parent")
        );

        // A later write in the session task is invisible to the task.
        parser.vars().set_one(
            L!("task_probe"),
            EnvSetMode::default(),
            L!("later").to_owned(),
        );
        assert_eq!(
            task_vars.get(L!("task_probe")).unwrap().as_string(),
            L!("task")
        );

        // The current-directory descriptor is shared with the started task.
        assert!(Arc::ptr_eq(
            parser
                .task_descriptors()
                .cwd_fd()
                .expect("the session current-directory descriptor"),
            task.descriptors()
                .cwd_fd()
                .expect("the task current-directory descriptor"),
        ));

        // The current task's descriptors are the base a started task inherits.
        parser.descriptor_table_mut().insert(
            3,
            Arc::new(make_autoclose_pipes().expect("a descriptor pipe").write),
        );
        let descriptor_task_id = parser.create_task();
        let descriptor_task = parser
            .task(descriptor_task_id)
            .expect("the task with descriptors");
        assert!(
            descriptor_task
                .descriptors()
                .descriptor_table()
                .get(3)
                .is_some()
        );

        parser.functions_mut().remove(L!("task_probe_function"));
    }

    #[test]
    fn test_descriptor_table_shares_entries_and_copies_on_write() {
        let first = make_autoclose_pipes().expect("the first pipe");
        let first_write_fd = first.write.as_raw_fd();
        let second = make_autoclose_pipes().expect("the second pipe");
        let second_write_fd = second.write.as_raw_fd();
        let mut table = DescriptorTable::default();
        table.insert(3, Arc::new(first.write));
        table.insert(5, Arc::new(first.read));
        table.insert(7, Arc::new(second.write));

        let mut copy = table.clone();
        assert_eq!(
            copy.get(5).unwrap().as_raw_fd(),
            table.get(5).unwrap().as_raw_fd()
        );
        copy.remove(5);
        assert!(copy.get(5).is_none());
        assert!(table.get(5).is_some());

        copy.insert(
            3,
            Arc::new(make_autoclose_pipes().expect("the replacement pipe").write),
        );
        assert_ne!(copy.get(3).unwrap().as_raw_fd(), first_write_fd);
        assert_eq!(table.get(3).unwrap().as_raw_fd(), first_write_fd);
        assert_eq!(table.get(7).unwrap().as_raw_fd(), second_write_fd);
    }

    #[test]
    fn test_descriptor_table_records_a_chain() {
        let pipes = make_autoclose_pipes().expect("a pipe");
        let write_fd = pipes.write.as_raw_fd();
        let mut chain = IoChain::new();
        chain.push(Arc::new(IoPipe::new(1, false, pipes.write)));
        chain.push(Arc::new(IoFd::new(2, 1)));

        let mut table = DescriptorTable::default();
        table.record_from_chain(&chain);
        assert_eq!(table.get(1).unwrap().as_raw_fd(), write_fd);
        assert_eq!(table.get(2).unwrap().as_raw_fd(), write_fd);

        let launch = table.to_io_chain();
        assert_eq!(launch.io_for_fd(1).unwrap().source_fd(), write_fd);
        assert_eq!(launch.io_for_fd(2).unwrap().source_fd(), write_fd);
        assert!(launch.io_for_fd(0).is_none());
    }

    #[test]
    fn test_descriptor_table_rebinds_a_context_chain() {
        // A context replaces the descriptor it owns and records the descriptors it aliases and
        // closes; a descriptor it leaves at the shell's own number stops being recorded.
        let pipes = make_autoclose_pipes().expect("a pipe");
        let write_fd = pipes.write.as_raw_fd();
        let mut chain = IoChain::new();
        chain.push(Arc::new(IoPipe::new(1, false, pipes.write)));
        chain.push(Arc::new(IoFd::new(2, 1)));
        chain.push(Arc::new(IoFd::new(3, 3)));
        chain.push(Arc::new(IoClose::new(9)));

        let mut table = DescriptorTable::default();
        table.insert(
            1,
            Arc::new(make_autoclose_pipes().expect("the replaced pipe").write),
        );
        table.insert(
            3,
            Arc::new(make_autoclose_pipes().expect("the reset pipe").write),
        );
        table.record_from_chain(&chain);

        assert_eq!(table.get(1).unwrap().as_raw_fd(), write_fd);
        assert_eq!(table.get(2).unwrap().as_raw_fd(), write_fd);
        assert!(table.get(3).is_none());
        assert!(table.get(9).is_none());

        let launch = table.to_io_chain();
        assert!(
            launch
                .0
                .iter()
                .any(|io| { io.io_mode() == IoMode::Close && io.fd() == 9 })
        );
    }

    #[test]
    fn test_task_table_rejects_stale_identity() {
        let (mut table, session_id) = TaskTable::new(Task::session(EnvStack::new(), None));
        assert!(table.get(session_id).is_some());

        let task_id = table.insert(Task::session(EnvStack::new(), None));
        assert!(table.get(task_id).is_some());
        assert!(table.remove(task_id).is_some());
        assert!(table.get(task_id).is_none());

        let reused_id = table.insert(Task::session(EnvStack::new(), None));
        assert_ne!(reused_id, task_id);
        assert!(table.get(reused_id).is_some());
        assert!(table.get(task_id).is_none());

        let task = table.get_mut(reused_id).expect("the reused slot task");
        assert!(task.transition_lifecycle_to(TaskLifecycle::Running));
        assert!(!task.transition_lifecycle_to(TaskLifecycle::Runnable));
        assert!(task.transition_lifecycle_to(TaskLifecycle::Blocked));
        assert!(task.transition_lifecycle_to(TaskLifecycle::Suspended));
        assert!(task.transition_lifecycle_to(TaskLifecycle::Runnable));
        assert!(task.transition_lifecycle_to(TaskLifecycle::Finished));
        for lifecycle in [
            TaskLifecycle::Runnable,
            TaskLifecycle::Running,
            TaskLifecycle::Blocked,
            TaskLifecycle::Suspended,
        ] {
            assert!(!task.transition_lifecycle_to(lifecycle));
            assert_eq!(task.lifecycle(), TaskLifecycle::Finished);
        }
    }

    #[test]
    #[serial]
    fn test_completion_session_shares_the_evaluations_store() {
        test_init();
        let mut parser = TestParser::new();
        let source_id = parser.create_task();
        let session = {
            let source = parser.task(source_id).expect("the started task");
            Task::completion_session(source)
        };
        assert_eq!(session.lifecycle(), TaskLifecycle::Running);
        assert!(session.frames().is_empty());

        // The completion events read the store the evaluation wrote: a write through either view is
        // visible in the other.
        session.store().variables().set_one(
            L!("completion_probe"),
            EnvSetMode::default(),
            L!("session").to_owned(),
        );
        assert_eq!(
            parser
                .task(source_id)
                .expect("the source task")
                .store()
                .variables()
                .get(L!("completion_probe"))
                .expect("the session's write is shared")
                .as_string(),
            L!("session")
        );

        parser
            .task(source_id)
            .expect("the source task")
            .store()
            .variables()
            .set_one(
                L!("completion_probe"),
                EnvSetMode::default(),
                L!("source").to_owned(),
            );
        assert_eq!(
            session
                .store()
                .variables()
                .get(L!("completion_probe"))
                .expect("the source's write is shared")
                .as_string(),
            L!("source")
        );
    }
}
