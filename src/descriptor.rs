//! Resolved descriptor bindings: what a descriptor execution sees and the assignment that realizes
//! it in a child.
//!
//! A binding names the thing a descriptor refers to. Redirections resolve when they are recorded,
//! so a binding never holds an unresolved alias. A scope is an ordered stack of binding layers;
//! lookup is the newest binding for a descriptor. Realization uses only the effective bindings and
//! orders the descriptor assignments by the dependencies between their source and target
//! descriptors.

use crate::fds::wopen_cloexec;
use crate::flog::{flogf, should_flog};
use crate::io::{CapturePipe, IoBuffer};
use crate::path::path_apply_working_directory;
use crate::prelude::*;
use crate::redirection::{Dup2List, RedirectionMode, RedirectionSpecList};
use crate::wutil::{wdirname, wstat};
use fish_util::perror;
use libc::{STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use nix::{errno::Errno, fcntl::OFlag, sys::stat::Mode};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::sync::Arc;

/// A resource the shell holds for a descriptor.
#[derive(Clone)]
pub(crate) enum FdResource {
    /// An opened descriptor. A file, a pipe end, a socket or a device all have this shape; their
    /// kernel kind is classified separately where it matters.
    Descriptor(Arc<OwnedFd>),
    /// A capture pipe that receives the elements the shell writes.
    CapturePipe(Arc<CapturePipe>),
}

impl FdResource {
    /// Return the descriptor a bound target writes through or reads from.
    pub(crate) fn raw_fd(&self) -> RawFd {
        match self {
            FdResource::Descriptor(descriptor) => descriptor.as_raw_fd(),
            FdResource::CapturePipe(capture_pipe) => capture_pipe.write_fd(),
        }
    }

    /// Return the sink this resource writes through.
    pub(crate) fn output_sink(&self) -> OutputSink {
        match self {
            FdResource::Descriptor(descriptor) => OutputSink::Descriptor(descriptor.as_raw_fd()),
            FdResource::CapturePipe(capture_pipe) => {
                OutputSink::Buffer(capture_pipe.buffer().clone())
            }
        }
    }
}

impl std::fmt::Debug for FdResource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FdResource::Descriptor(descriptor) => write!(f, "fd#{}", descriptor.as_raw_fd()),
            FdResource::CapturePipe(capture_pipe) => {
                write!(f, "capture_pipe#{}", capture_pipe.write_fd())
            }
        }
    }
}

/// What a descriptor designates.
#[derive(Clone, Debug)]
pub(crate) enum FdReferent {
    /// The shell process's own descriptor of this number.
    Shell(RawFd),
    /// A resource the shell holds.
    Resource(FdResource),
}

impl FdReferent {
    /// Return this process's descriptor of `fd`.
    pub(crate) fn shell(fd: RawFd) -> Self {
        FdReferent::Shell(fd)
    }

    /// Return a descriptor resource.
    pub(crate) fn descriptor(descriptor: Arc<OwnedFd>) -> Self {
        FdReferent::Resource(FdResource::Descriptor(descriptor))
    }

    /// Return a capture pipe resource.
    pub(crate) fn capture_pipe(capture_pipe: Arc<CapturePipe>) -> Self {
        FdReferent::Resource(FdResource::CapturePipe(capture_pipe))
    }

    /// Return whether this referent is a capture pipe.
    pub(crate) fn is_capture_pipe(&self) -> bool {
        matches!(self, FdReferent::Resource(FdResource::CapturePipe(_)))
    }

    /// Return the referent's descriptor, when it names or holds one.
    pub(crate) fn raw_fd(&self) -> RawFd {
        match self {
            FdReferent::Shell(fd) => *fd,
            FdReferent::Resource(resource) => resource.raw_fd(),
        }
    }

    /// Return the sink this referent writes through.
    pub(crate) fn output_sink(&self) -> OutputSink {
        match self {
            FdReferent::Shell(fd) => OutputSink::Descriptor(*fd),
            FdReferent::Resource(resource) => resource.output_sink(),
        }
    }
}

/// Where produced bytes or elements go, projected from a descriptor referent.
#[derive(Clone)]
pub(crate) enum OutputSink {
    /// A descriptor.
    Descriptor(RawFd),
    /// The command's output buffer.
    Buffer(IoBuffer),
    /// The bytes or elements are dropped.
    Discard,
}

/// How a binding came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BindingOrigin {
    /// An automatic standard binding of an execution.
    Standard,
    /// A descriptor the job bound for a stage.
    JobPipe,
    /// A redirection that creates, opens or closes a descriptor.
    Redirection,
    /// An fd redirection, recording the source descriptor number it named.
    Alias(RawFd),
    /// A recorded descriptor adopted by a constructed task.
    Handoff,
    /// A descriptor the resuming command lent to a continuation.
    Lend,
    /// A descriptor that shadows a capture pipe for a background execution.
    Strip,
}

impl BindingOrigin {
    /// Return whether the binding is an automatic execution binding rather than a redirection.
    pub(crate) fn is_automatic(self) -> bool {
        matches!(
            self,
            BindingOrigin::Standard | BindingOrigin::Lend | BindingOrigin::Strip
        )
    }
}

/// One descriptor binding.
///
/// The absence of a binding is unbound (the shell process's descriptor); a binding with no
/// referent closes the descriptor.
#[derive(Clone, Debug)]
pub(crate) struct FdBinding {
    pub(crate) fd: RawFd,
    pub(crate) referent: Option<FdReferent>,
    pub(crate) origin: BindingOrigin,
}

impl FdBinding {
    /// Return a binding of `fd` to `referent`.
    pub(crate) fn new(fd: RawFd, referent: Option<FdReferent>, origin: BindingOrigin) -> Self {
        FdBinding {
            fd,
            referent,
            origin,
        }
    }

    /// Return a binding that closes `fd`.
    pub(crate) fn closed(fd: RawFd, origin: BindingOrigin) -> Self {
        FdBinding::new(fd, None, origin)
    }
}

/// An ordered set of descriptor bindings.
#[derive(Clone, Debug, Default)]
pub(crate) struct BindingLayer {
    bindings: Vec<FdBinding>,
}

impl BindingLayer {
    /// Return an empty layer.
    pub(crate) fn new() -> Self {
        BindingLayer::default()
    }

    /// Return a layer holding one binding.
    pub(crate) fn from_binding(binding: FdBinding) -> Self {
        BindingLayer {
            bindings: vec![binding],
        }
    }

    /// Return a layer holding `bindings` in order.
    #[cfg(test)]
    pub(crate) fn from_bindings(bindings: Vec<FdBinding>) -> Self {
        BindingLayer { bindings }
    }

    /// Return the standard layer of an execution.
    pub(crate) fn standard(standard: [FdReferent; 3]) -> Self {
        let mut layer = BindingLayer::new();
        for (fd, referent) in standard.into_iter().enumerate() {
            layer.push(FdBinding::new(
                fd as RawFd,
                Some(referent),
                BindingOrigin::Standard,
            ));
        }
        layer
    }

    /// Append `binding` to this layer.
    pub(crate) fn push(&mut self, binding: FdBinding) {
        self.bindings.push(binding);
    }

    /// Return the bindings in the order they were recorded.
    pub(crate) fn bindings(&self) -> &[FdBinding] {
        &self.bindings
    }

    /// Return whether the layer has no bindings.
    pub(crate) fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Return the newest binding for `fd` in this layer.
    pub(crate) fn binding(&self, fd: RawFd) -> Option<&FdBinding> {
        self.bindings.iter().rev().find(|binding| binding.fd == fd)
    }
}

struct LayerNode {
    layer: Arc<BindingLayer>,
    below: DescriptorScope,
}

/// An ordered stack of binding layers.
#[derive(Clone, Default)]
pub struct DescriptorScope {
    top: Option<Arc<LayerNode>>,
}

impl std::fmt::Debug for DescriptorScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[")?;
        let mut first = true;
        for layer in self.layers_top_down() {
            for binding in layer.bindings() {
                if !first {
                    f.write_str(", ")?;
                }
                first = false;
                write!(
                    f,
                    "{}=>{:?} ({:?})",
                    binding.fd, binding.referent, binding.origin
                )?;
            }
        }
        f.write_str("]")
    }
}

impl DescriptorScope {
    /// Return an empty scope.
    pub fn new() -> Self {
        DescriptorScope::default()
    }

    /// Return the scope of a root execution: the shell process's standard descriptors and no
    /// explicit bindings.
    pub fn root() -> Self {
        DescriptorScope::new().push(BindingLayer::standard([
            FdReferent::shell(STDIN_FILENO),
            FdReferent::shell(STDOUT_FILENO),
            FdReferent::shell(STDERR_FILENO),
        ]))
    }

    /// Return a scope of a fresh execution over this scope: its own standard descriptors, with the
    /// explicit bindings of this scope visible through shadowing.
    pub(crate) fn with_standard(&self, standard: [FdReferent; 3]) -> Self {
        self.push(BindingLayer::standard(standard))
    }

    /// Return a fresh execution over this scope with the shell process's standard descriptors.
    pub(crate) fn with_shell_standard(&self) -> Self {
        self.with_standard([
            FdReferent::shell(STDIN_FILENO),
            FdReferent::shell(STDOUT_FILENO),
            FdReferent::shell(STDERR_FILENO),
        ])
    }

    /// Return a scope with `layer` on top.
    pub(crate) fn push(&self, layer: BindingLayer) -> Self {
        self.push_shared(Arc::new(layer))
    }

    /// Return a scope with the shared `layer` on top.
    pub(crate) fn push_shared(&self, layer: Arc<BindingLayer>) -> Self {
        DescriptorScope {
            top: Some(Arc::new(LayerNode {
                layer,
                below: self.clone(),
            })),
        }
    }

    /// Return a scope with one binding on top.
    pub(crate) fn push_binding(&self, binding: FdBinding) -> Self {
        self.push(BindingLayer::from_binding(binding))
    }

    /// Return the layers of this scope from newest to oldest.
    fn layers_top_down(&self) -> Vec<Arc<BindingLayer>> {
        let mut layers = Vec::new();
        let mut cursor = self.top.as_ref();
        while let Some(node) = cursor {
            layers.push(Arc::clone(&node.layer));
            cursor = node.below.top.as_ref();
        }
        layers
    }

    /// Return a scope with `upper`'s layers on top of this scope.
    pub(crate) fn over(&self, upper: &DescriptorScope) -> Self {
        let layers = upper.layers_top_down();
        let mut result = self.clone();
        for layer in layers.into_iter().rev() {
            result = result.push_shared(layer);
        }
        result
    }

    /// Return the newest binding for `fd`.
    pub(crate) fn binding(&self, fd: RawFd) -> Option<&FdBinding> {
        let mut cursor = self.top.as_deref();
        while let Some(node) = cursor {
            if let Some(binding) = node.layer.binding(fd) {
                return Some(binding);
            }
            cursor = node.below.top.as_deref();
        }
        None
    }

    /// Return what `fd` designates.
    ///
    /// An unbound descriptor is `Shell(fd)`; `None` means the newest binding closes it.
    pub(crate) fn referent(&self, fd: RawFd) -> Option<FdReferent> {
        match self.binding(fd) {
            Some(binding) => binding.referent.clone(),
            None => Some(FdReferent::shell(fd)),
        }
    }

    /// Return where `fd` writes in this scope.
    ///
    /// A closed binding and an unbound descriptor discard; an explicit `Shell(fd)` writes to the
    /// shell's descriptor.
    pub(crate) fn output_sink(&self, fd: RawFd) -> OutputSink {
        match self.binding(fd) {
            Some(binding) => match &binding.referent {
                Some(referent) => referent.output_sink(),
                None => OutputSink::Discard,
            },
            None => OutputSink::Discard,
        }
    }

    /// Return the newest binding for each descriptor this scope binds.
    pub(crate) fn effective_bindings(&self) -> BTreeMap<RawFd, FdBinding> {
        let mut bindings = BTreeMap::new();
        for layer in self.layers_top_down() {
            for binding in layer.bindings().iter().rev() {
                bindings
                    .entry(binding.fd)
                    .or_insert_with(|| binding.clone());
            }
        }
        bindings
    }

    /// Return the effective bindings that name a capture pipe.
    pub(crate) fn effective_capture_pipes(&self) -> Vec<FdBinding> {
        self.effective_bindings()
            .into_values()
            .filter(|binding| {
                binding
                    .referent
                    .as_ref()
                    .is_some_and(FdReferent::is_capture_pipe)
            })
            .collect()
    }

    /// Return this scope with every capture pipe shadowed by the shell descriptor of its number.
    ///
    /// A background job does not hold the capture pipe of the evaluation that started it. The strip
    /// layer shadows each capture pipe without revealing a binding beneath it; a background
    /// execution gets the shell's own descriptor for that slot.
    pub(crate) fn strip_capture_pipes(&self) -> Self {
        let mut layer = BindingLayer::new();
        for (fd, binding) in self.effective_bindings() {
            if binding
                .referent
                .as_ref()
                .is_some_and(FdReferent::is_capture_pipe)
            {
                layer.push(FdBinding::new(
                    fd,
                    Some(FdReferent::shell(fd)),
                    BindingOrigin::Strip,
                ));
            }
        }
        if layer.is_empty() {
            self.clone()
        } else {
            self.push(layer)
        }
    }

    /// Return the layer that lends this scope's destinations to a resumed task.
    ///
    /// The resuming command supplies its standard output and standard error and every explicitly
    /// bound descriptor it carries. Standard input and descriptors it does not bind stay with the
    /// task.
    pub(crate) fn lending_layer(&self) -> BindingLayer {
        let mut layer = BindingLayer::new();
        for fd in [STDOUT_FILENO, STDERR_FILENO] {
            layer.push(FdBinding::new(fd, self.referent(fd), BindingOrigin::Lend));
        }
        for (fd, binding) in self.effective_bindings() {
            if (0..=2).contains(&fd) {
                continue;
            }
            layer.push(FdBinding::new(fd, binding.referent, BindingOrigin::Lend));
        }
        layer
    }

    /// Resolve `specs` against this scope, returning the layer they form.
    ///
    /// Each specification sees the bindings recorded before it. Return the layer and whether every
    /// path-based redirection opened successfully.
    pub(crate) fn redirection_layer(
        &self,
        specs: &RedirectionSpecList,
        pwd: &wstr,
    ) -> (BindingLayer, bool) {
        let mut have_error = false;
        let mut layer = BindingLayer::new();

        let print_error = |err, target: &wstr| {
            if [Errno::ENOENT, Errno::ENOTDIR].contains(&err) {
                flogf!(warning, FILE_ERROR, target);
                let mut dname: &wstr = target;
                while !dname.is_empty() {
                    let next: &wstr = wdirname(dname);
                    if let Ok(md) = wstat(next) {
                        if !md.is_dir() {
                            flogf!(warning, "Path '%s' is not a directory", next);
                        } else {
                            flogf!(warning, "Path '%s' does not exist", dname);
                        }
                        break;
                    }
                    dname = next;
                }
            } else if err != Errno::EINTR {
                flogf!(warning, FILE_ERROR, target);
                perror("open");
            }
        };

        let resolve = |layer: &BindingLayer, fd: RawFd| -> Option<FdReferent> {
            match layer.binding(fd) {
                Some(binding) => binding.referent.clone(),
                None => self.referent(fd),
            }
        };

        for spec in specs {
            match spec.mode {
                RedirectionMode::Fd => {
                    if spec.is_close() {
                        layer.push(FdBinding::closed(spec.fd, BindingOrigin::Redirection));
                    } else {
                        let target_fd = spec
                            .get_target_as_fd()
                            .expect("fd redirection should have been validated already");
                        let referent = resolve(&layer, target_fd);
                        layer.push(FdBinding::new(
                            spec.fd,
                            referent,
                            BindingOrigin::Alias(target_fd),
                        ));
                    }
                }
                _ => {
                    // Path-based redirection. The opened descriptor is CLOEXEC and owned by the
                    // binding; a failed open leaves the descriptor closed and records the failure.
                    let path = path_apply_working_directory(&spec.target, pwd);
                    let oflags = spec.oflags();

                    match wopen_cloexec(&path, oflags, OPEN_MASK) {
                        Ok(file) => {
                            let descriptor = Arc::new(OwnedFd::from(file));
                            layer.push(FdBinding::new(
                                spec.fd,
                                Some(FdReferent::descriptor(descriptor)),
                                BindingOrigin::Redirection,
                            ));
                        }
                        Err(err) => {
                            if oflags.contains(OFlag::O_EXCL) && err == nix::Error::EEXIST {
                                flogf!(warning, NOCLOB_ERROR, spec.target);
                            } else if spec.mode != RedirectionMode::TryInput
                                && should_flog!(warning)
                            {
                                print_error(Errno::last(), &spec.target);
                            }
                            if spec.mode != RedirectionMode::TryInput {
                                layer.push(FdBinding::closed(spec.fd, BindingOrigin::Redirection));
                                have_error = true;
                                continue;
                            }
                            match wopen_cloexec(L!("/dev/null"), oflags, OPEN_MASK) {
                                Ok(file) => {
                                    let descriptor = Arc::new(OwnedFd::from(file));
                                    layer.push(FdBinding::new(
                                        spec.fd,
                                        Some(FdReferent::descriptor(descriptor)),
                                        BindingOrigin::Redirection,
                                    ));
                                }
                                _ => {
                                    if should_flog!(warning) {
                                        print_error(Errno::last(), L!("/dev/null"));
                                    }
                                    layer.push(FdBinding::closed(
                                        spec.fd,
                                        BindingOrigin::Redirection,
                                    ));
                                    have_error = true;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        (layer, !have_error)
    }

    /// Resolve `specs` against this scope and return the scope with their layer on top.
    pub(crate) fn with_redirections(
        &self,
        specs: &RedirectionSpecList,
        pwd: &wstr,
    ) -> Option<Self> {
        let (layer, ok) = self.redirection_layer(specs, pwd);
        if !ok {
            return None;
        }
        if layer.is_empty() {
            Some(self.clone())
        } else {
            Some(self.push(layer))
        }
    }

    /// Return the assignment that realizes this scope's effective bindings in a child.
    pub(crate) fn assignment(&self) -> DescriptorAssignment {
        let actions: Vec<AssignmentAction> = self
            .effective_bindings()
            .into_iter()
            .filter_map(|(target, binding)| {
                if binding.origin.is_automatic()
                    && matches!(
                        &binding.referent,
                        Some(FdReferent::Shell(source)) if *source == target
                    )
                {
                    return None;
                }
                Some(AssignmentAction {
                    target,
                    source: binding.referent.as_ref().map(FdReferent::raw_fd),
                })
            })
            .collect();
        let mut planner = AssignmentPlanner {
            actions,
            temps: Vec::new(),
        };
        planner.plan()
    }
}

impl DescriptorScope {
    /// Return the effective binding for a descriptor as a raw source, for a caller that only needs
    /// the descriptor.
    pub(crate) fn resolve_fd(&self, fd: RawFd) -> Option<RawFd> {
        match self.referent(fd) {
            None => None,
            Some(FdReferent::Shell(raw)) => Some(raw),
            Some(FdReferent::Resource(FdResource::Descriptor(descriptor))) => {
                Some(descriptor.as_raw_fd())
            }
            Some(FdReferent::Resource(FdResource::CapturePipe(_))) => None,
        }
    }
}

/// One descriptor assignment: the target and the descriptor it takes its value from.
struct AssignmentAction {
    target: RawFd,
    source: Option<RawFd>,
}

impl AssignmentAction {
    /// Return whether this action changes the target descriptor's value.
    fn clobbers(&self) -> bool {
        self.source.is_none() || self.source != Some(self.target)
    }
}

struct AssignmentPlanner {
    actions: Vec<AssignmentAction>,
    temps: Vec<OwnedFd>,
}

impl AssignmentPlanner {
    fn plan(&mut self) -> DescriptorAssignment {
        loop {
            let (order, remaining) = self.order();
            if remaining.is_empty() {
                return DescriptorAssignment {
                    dup2s: self.dup2_list(&order),
                    _temps: std::mem::take(&mut self.temps),
                };
            }
            let Some(candidate) = self.cycle_candidate(&remaining) else {
                break;
            };
            let source = self.actions[candidate]
                .source
                .expect("a cycle candidate reads a descriptor");
            let floor = self
                .actions
                .iter()
                .flat_map(|action| std::iter::once(action.target).chain(action.source))
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            let Ok(temp) = duplicate_above(source, floor) else {
                break;
            };
            self.actions[candidate].source = Some(temp.as_raw_fd());
            self.temps.push(temp);
        }

        let order: Vec<usize> = (0..self.actions.len()).collect();
        DescriptorAssignment {
            dup2s: self.dup2_list(&order),
            _temps: std::mem::take(&mut self.temps),
        }
    }

    /// Return the assignment order and the actions a cycle left unordered.
    fn order(&self) -> (Vec<usize>, Vec<usize>) {
        let n = self.actions.len();
        let mut adjacency = vec![Vec::new(); n];
        let mut indegree = vec![0_usize; n];
        for (reader, action) in self.actions.iter().enumerate() {
            let Some(source) = action.source else {
                continue;
            };
            if source == action.target {
                continue;
            }
            for (writer, candidate) in self.actions.iter().enumerate() {
                if reader != writer && candidate.target == source && candidate.clobbers() {
                    adjacency[reader].push(writer);
                    indegree[writer] += 1;
                }
            }
        }
        let mut ready: Vec<usize> = (0..n).filter(|index| indegree[*index] == 0).collect();
        let mut order = Vec::with_capacity(n);
        while let Some(index) = ready.first().copied() {
            ready.remove(0);
            order.push(index);
            for &next in &adjacency[index] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    ready.push(next);
                    ready.sort_unstable();
                }
            }
        }
        let remaining = (0..n).filter(|index| indegree[*index] > 0).collect();
        (order, remaining)
    }

    /// Return an action in `remaining` that reads a descriptor another action in the set writes.
    fn cycle_candidate(&self, remaining: &[usize]) -> Option<usize> {
        remaining.iter().copied().find(|&reader| {
            let action = &self.actions[reader];
            let Some(source) = action.source else {
                return false;
            };
            source != action.target
                && remaining.iter().any(|&writer| {
                    writer != reader
                        && self.actions[writer].target == source
                        && self.actions[writer].clobbers()
                })
        })
    }

    fn dup2_list(&self, order: &[usize]) -> Dup2List {
        let mut list = Dup2List::new();
        for &index in order {
            let action = &self.actions[index];
            match action.source {
                Some(source) => list.add_dup2(source, action.target),
                None => list.add_close(action.target),
            }
        }
        list
    }
}

/// The descriptor assignment for a child process, with the temporary descriptors that keep a
/// repeated source open until the assignment runs.
pub(crate) struct DescriptorAssignment {
    dup2s: Dup2List,
    _temps: Vec<OwnedFd>,
}

impl DescriptorAssignment {
    /// Return the descriptor actions.
    pub(crate) fn dup2s(&self) -> &Dup2List {
        &self.dup2s
    }
}

/// Return a second descriptor for `fd`, at or above `floor`, close-on-exec.
fn duplicate_above(fd: RawFd, floor: RawFd) -> nix::Result<OwnedFd> {
    // SAFETY: `fd` is a descriptor number; `F_DUPFD_CLOEXEC` reads the descriptor table without
    // dereferencing the number.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let new_fd = nix::fcntl::fcntl(borrowed, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(floor))?;
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

/// File redirection error message.
const FILE_ERROR: &wstr = L!("An error occurred while redirecting file '%s'");
const NOCLOB_ERROR: &wstr = L!("The file '%s' already exists");

/// Base open mode to pass to calls to open.
const OPEN_MASK: Mode = Mode::from_bits_truncate(0o666);

#[cfg(test)]
mod tests {
    use super::{
        BindingLayer, BindingOrigin, DescriptorScope, FdBinding, FdReferent, FdResource, OutputSink,
    };
    use crate::fds::make_autoclose_pipes;
    use crate::io::{CapturePipe, SeparationType};
    use crate::redirection::{RedirectionMode, RedirectionSpec};
    use crate::tests::prelude::*;
    use fish_widestring::{L, ToWString as _};
    use libc::{STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
    use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
    use std::sync::Arc;

    fn descriptor(owned: OwnedFd) -> FdReferent {
        FdReferent::descriptor(Arc::new(owned))
    }

    fn descriptor_resource() -> (FdReferent, RawFd) {
        let pipes = make_autoclose_pipes().expect("a pipe");
        let raw = pipes.write.as_raw_fd();
        (descriptor(pipes.write), raw)
    }

    fn raw_referent(scope: &DescriptorScope, fd: RawFd) -> Option<RawFd> {
        scope.referent(fd).map(|referent| referent.raw_fd())
    }

    fn binding_state(
        scope: &DescriptorScope,
        fd: RawFd,
    ) -> (bool, Option<RawFd>, Option<BindingOrigin>) {
        match scope.binding(fd) {
            Some(binding) => (
                true,
                binding.referent.as_ref().map(FdReferent::raw_fd),
                Some(binding.origin),
            ),
            None => (false, None, None),
        }
    }

    #[test]
    fn lookup_shadows_and_distinguishes_closed_from_unbound() {
        let base = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(3, Some(FdReferent::shell(1)), BindingOrigin::Alias(1)),
            FdBinding::closed(4, BindingOrigin::Redirection),
            FdBinding::new(5, Some(FdReferent::shell(2)), BindingOrigin::JobPipe),
        ]));
        let top = base.push(BindingLayer::from_bindings(vec![FdBinding::closed(
            3,
            BindingOrigin::Redirection,
        )]));

        assert!(
            top.binding(3)
                .is_some_and(|binding| binding.referent.is_none())
        );
        assert!(top.referent(3).is_none());
        assert!(base.binding(3).is_some());
        assert!(top.referent(4).is_none());
        assert_eq!(top.referent(6).map(|referent| referent.raw_fd()), Some(6));
        assert_eq!(
            base.binding(3).map(|binding| binding.origin),
            Some(BindingOrigin::Alias(1))
        );
        assert_eq!(
            base.binding(5).map(|binding| binding.origin),
            Some(BindingOrigin::JobPipe)
        );
        assert_eq!(
            top.binding(3).map(|binding| binding.origin),
            Some(BindingOrigin::Redirection)
        );
        assert!(matches!(
            base.referent(5),
            Some(FdReferent::Shell(raw)) if raw == 2
        ));
    }

    #[test]
    fn root_has_only_standard_layer() {
        let root = DescriptorScope::root();
        let layers = root.layers_top_down();
        assert_eq!(layers.len(), 1, "a root execution has no parent layer");
        for binding in layers[0].bindings() {
            assert!(
                matches!(&binding.referent, Some(FdReferent::Shell(raw)) if *raw == binding.fd),
                "every root binding names the shell descriptor of its own number"
            );
            assert_eq!(binding.origin, BindingOrigin::Standard);
            assert!(
                (STDIN_FILENO..=STDERR_FILENO).contains(&binding.fd),
                "a root execution binds only standard descriptors"
            );
        }
        for fd in [STDIN_FILENO, STDOUT_FILENO, STDERR_FILENO] {
            assert!(root.binding(fd).is_some(), "root binds standard fd {fd}");
        }
        assert!(root.binding(3).is_none());
    }

    // A handoff binding is an explicit inherited descriptor, not an automatic one. Capture
    // stripping may shadow a capture pipe, but it must leave the adopted endpoint in place;
    // the endpoint is the task's own descriptor, not an output buffer of the launching evaluation.
    #[test]
    fn handoff_binding_is_explicit_and_assigned() {
        test_init();
        let (resource, resource_fd) = descriptor_resource();
        assert!(!BindingOrigin::Handoff.is_automatic());
        let scope = DescriptorScope::new()
            .push_binding(FdBinding::new(3, Some(resource), BindingOrigin::Handoff))
            .push_binding(FdBinding::new(
                5,
                Some(FdReferent::capture_pipe(
                    CapturePipe::create(1024).expect("a capture pipe"),
                )),
                BindingOrigin::Redirection,
            ));
        assert_eq!(
            scope.binding(3).expect("the handoff is bound").origin,
            BindingOrigin::Handoff
        );
        let assignment = scope.assignment();
        assert!(
            assignment
                .dup2s()
                .get_actions()
                .iter()
                .any(|action| action.src == resource_fd && action.target == 3),
            "the handoff is realized as a descriptor assignment"
        );
        let stripped = scope.strip_capture_pipes();
        assert_eq!(
            stripped
                .binding(3)
                .expect("the handoff survives capture stripping")
                .origin,
            BindingOrigin::Handoff
        );
        assert_eq!(
            stripped
                .binding(3)
                .expect("the handoff remains")
                .referent
                .as_ref()
                .map(FdReferent::raw_fd),
            Some(resource_fd)
        );
        assert_eq!(
            stripped.binding(5).expect("the capture is stripped").origin,
            BindingOrigin::Strip
        );
    }

    #[test]
    fn output_sink_projects_bindings() {
        test_init();
        let pipes = make_autoclose_pipes().expect("a pipe");
        let write_fd = pipes.write.as_raw_fd();
        let capture_pipe = CapturePipe::create(1024).expect("a capture pipe");
        let scope = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(descriptor(pipes.write)), BindingOrigin::Redirection),
            FdBinding::new(
                3,
                Some(FdReferent::capture_pipe(Arc::clone(&capture_pipe))),
                BindingOrigin::Redirection,
            ),
            FdBinding::new(4, Some(FdReferent::shell(4)), BindingOrigin::Alias(4)),
            FdBinding::closed(5, BindingOrigin::Redirection),
            FdBinding::new(
                7,
                Some(FdReferent::capture_pipe(capture_pipe)),
                BindingOrigin::Redirection,
            ),
        ]));

        assert!(matches!(scope.output_sink(1), OutputSink::Descriptor(fd) if fd == write_fd));
        assert!(matches!(scope.output_sink(3), OutputSink::Buffer(_)));
        assert!(matches!(scope.output_sink(4), OutputSink::Descriptor(4)));
        assert!(matches!(scope.output_sink(5), OutputSink::Discard));
        assert!(matches!(scope.output_sink(6), OutputSink::Discard));
        let OutputSink::Buffer(first) = scope.output_sink(3) else {
            panic!("fd 3 is bound to a capture");
        };
        let OutputSink::Buffer(second) = scope.output_sink(7) else {
            panic!("fd 7 is bound to the same capture");
        };
        assert!(
            first.append(b"shared", SeparationType::Explicitly),
            "the capture buffer accepts the element"
        );
        assert!(
            second.take_elements().iter().any(|element| {
                element.contents.as_slice() == &b"shared"[..]
                    && element.separation == SeparationType::Explicitly
            }),
            "both descriptor bindings share the capture's element buffer"
        );
    }

    #[test]
    fn redirectory_order_resolves_aliases_once() {
        let first = DescriptorScope::new().redirection_layer(
            &vec![
                RedirectionSpec::new(3, RedirectionMode::Fd, L!("1").to_owned()),
                RedirectionSpec::new(1, RedirectionMode::Fd, L!("2").to_owned()),
            ],
            L!(""),
        );
        assert!(first.1);
        assert_eq!(
            first
                .0
                .binding(3)
                .and_then(|binding| binding.referent.as_ref())
                .map(FdReferent::raw_fd),
            Some(1)
        );
        assert_eq!(
            first
                .0
                .binding(1)
                .and_then(|binding| binding.referent.as_ref())
                .map(FdReferent::raw_fd),
            Some(2)
        );

        let second = DescriptorScope::new().redirection_layer(
            &vec![
                RedirectionSpec::new(1, RedirectionMode::Fd, L!("3").to_owned()),
                RedirectionSpec::new(3, RedirectionMode::Fd, L!("2").to_owned()),
            ],
            L!(""),
        );
        assert!(second.1);
        assert_eq!(
            second
                .0
                .binding(1)
                .and_then(|binding| binding.referent.as_ref())
                .map(FdReferent::raw_fd),
            Some(3)
        );
        assert_eq!(
            second
                .0
                .binding(3)
                .and_then(|binding| binding.referent.as_ref())
                .map(FdReferent::raw_fd),
            Some(2)
        );
    }

    #[test]
    fn redirection_recording_order_is_left_to_right() {
        let root = DescriptorScope::root();

        let (alias_before_file, ok) = root.redirection_layer(
            &vec![
                RedirectionSpec::new(3, RedirectionMode::Fd, L!("1").to_owned()),
                RedirectionSpec::new(1, RedirectionMode::Overwrite, L!("/dev/null").to_owned()),
            ],
            L!(""),
        );
        assert!(ok);
        let fd3 = alias_before_file
            .binding(3)
            .and_then(|binding| binding.referent.as_ref())
            .expect("fd 3 is recorded");
        assert!(
            matches!(fd3, FdReferent::Shell(fd) if *fd == 1),
            "3>&1 records the shell output before 1>file changes it"
        );
        assert_eq!(
            alias_before_file.binding(3).expect("fd 3 binding").origin,
            BindingOrigin::Alias(1)
        );
        assert!(matches!(
            alias_before_file
                .binding(1)
                .and_then(|binding| binding.referent.as_ref()),
            Some(FdReferent::Resource(FdResource::Descriptor(_)))
        ));

        let (alias_before_file_reverse, ok) = root.redirection_layer(
            &vec![
                RedirectionSpec::new(1, RedirectionMode::Fd, L!("3").to_owned()),
                RedirectionSpec::new(3, RedirectionMode::Overwrite, L!("/dev/null").to_owned()),
            ],
            L!(""),
        );
        assert!(ok);
        assert!(
            matches!(
                alias_before_file_reverse
                    .binding(1)
                    .and_then(|binding| binding.referent.as_ref()),
                Some(FdReferent::Shell(fd)) if *fd == 3
            ),
            "1>&3 records the unbound shell descriptor before 3>file"
        );
        assert!(matches!(
            alias_before_file_reverse
                .binding(3)
                .and_then(|binding| binding.referent.as_ref()),
            Some(FdReferent::Resource(FdResource::Descriptor(_)))
        ));

        let (file_before_alias, ok) = root.redirection_layer(
            &vec![
                RedirectionSpec::new(1, RedirectionMode::Overwrite, L!("/dev/null").to_owned()),
                RedirectionSpec::new(3, RedirectionMode::Fd, L!("1").to_owned()),
            ],
            L!(""),
        );
        assert!(ok);
        match (
            file_before_alias
                .binding(1)
                .and_then(|binding| binding.referent.as_ref()),
            file_before_alias
                .binding(3)
                .and_then(|binding| binding.referent.as_ref()),
        ) {
            (
                Some(FdReferent::Resource(FdResource::Descriptor(file))),
                Some(FdReferent::Resource(FdResource::Descriptor(alias))),
            ) => assert!(
                Arc::ptr_eq(file, alias),
                "1>file 3>&1 makes both descriptors name the same file resource"
            ),
            _ => panic!("1>file 3>&1 records a file resource for both descriptors"),
        }
        assert_eq!(
            file_before_alias.binding(3).expect("fd 3 binding").origin,
            BindingOrigin::Alias(1)
        );

        let (crossed, ok) = root.redirection_layer(
            &vec![
                RedirectionSpec::new(2, RedirectionMode::Fd, L!("1").to_owned()),
                RedirectionSpec::new(1, RedirectionMode::Fd, L!("2").to_owned()),
            ],
            L!(""),
        );
        assert!(ok);
        let fd2 = crossed
            .binding(2)
            .and_then(|binding| binding.referent.as_ref())
            .expect("fd 2 is recorded");
        let fd1 = crossed
            .binding(1)
            .and_then(|binding| binding.referent.as_ref())
            .expect("fd 1 is recorded");
        assert!(matches!(fd2, FdReferent::Shell(fd) if *fd == 1));
        assert!(matches!(fd1, FdReferent::Shell(fd) if *fd == 1));
        assert_eq!(
            crossed.binding(2).expect("fd 2 binding").origin,
            BindingOrigin::Alias(1)
        );
        assert_eq!(
            crossed.binding(1).expect("fd 1 binding").origin,
            BindingOrigin::Alias(2)
        );

        let (self_alias, ok) = root.redirection_layer(
            &vec![RedirectionSpec::new(
                3,
                RedirectionMode::Fd,
                L!("3").to_owned(),
            )],
            L!(""),
        );
        assert!(ok);
        let self_binding = self_alias.binding(3).expect("fd 3 is recorded");
        assert_eq!(self_binding.origin, BindingOrigin::Alias(3));
        assert!(matches!(
            self_binding.referent.as_ref(),
            Some(FdReferent::Shell(fd)) if *fd == 3
        ));
        let scope = root.push(self_alias);
        let assignment = scope.assignment();
        assert!(
            assignment
                .dup2s()
                .get_actions()
                .iter()
                .any(|action| action.target == 3 && action.src == 3),
            "an explicit self-alias remains an assignment"
        );
    }

    #[test]
    fn alias_to_a_bound_descriptor_names_the_resource() {
        let pipes = make_autoclose_pipes().expect("a pipe");
        let write_fd = pipes.write.as_raw_fd();
        let scope = DescriptorScope::new().push_binding(FdBinding::new(
            1,
            Some(descriptor(pipes.write)),
            BindingOrigin::JobPipe,
        ));
        let (layer, ok) = scope.redirection_layer(
            &vec![RedirectionSpec::new(
                3,
                RedirectionMode::Fd,
                L!("1").to_owned(),
            )],
            L!(""),
        );
        assert!(ok);
        assert_eq!(
            layer
                .binding(3)
                .and_then(|binding| binding.referent.as_ref())
                .map(FdReferent::raw_fd),
            Some(write_fd)
        );
    }

    #[test]
    fn realization_keeps_shell_standard_over_outer_file() {
        let (outer_file, outer_fd) = descriptor_resource();
        let scope = DescriptorScope::new()
            .push_binding(FdBinding::new(
                0,
                Some(outer_file),
                BindingOrigin::Redirection,
            ))
            .with_shell_standard();

        assert!(
            matches!(scope.referent(0), Some(FdReferent::Shell(fd)) if fd == 0),
            "the fresh standard layer hides the outer file"
        );
        let assignment = scope.assignment();
        let actions = assignment.dup2s().get_actions();
        assert!(
            actions.iter().all(|action| action.target != 0),
            "the superseded outer file is not applied to fd 0"
        );
        assert!(
            actions.iter().all(|action| action.src != outer_fd),
            "the superseded outer file is not read by the assignment"
        );
    }

    #[test]
    fn realization_orders_owned_resource_before_matching_target() {
        let (resource, resource_fd) = descriptor_resource();
        let scope = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(resource), BindingOrigin::Redirection),
            FdBinding::closed(resource_fd, BindingOrigin::Redirection),
        ]));
        let assignment = scope.assignment();
        let actions = assignment.dup2s().get_actions();
        let read_action = actions
            .iter()
            .position(|action| action.target == 1 && action.src == resource_fd)
            .expect("fd 1 reads the owned resource");
        let close_action = actions
            .iter()
            .position(|action| action.target == -1 && action.src == resource_fd)
            .expect("the coincident user fd is closed");
        assert!(
            read_action < close_action,
            "the resource is read before the fd with its number is written or closed"
        );
    }

    #[test]
    fn lending_layer_preserves_standard_input_and_explicit_presence() {
        test_init();
        let capture = CapturePipe::create(1024).expect("a capture pipe");
        let capture_identity = Arc::clone(&capture);
        let resumer = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(0, Some(FdReferent::shell(20)), BindingOrigin::Redirection),
            FdBinding::new(
                1,
                Some(FdReferent::capture_pipe(capture)),
                BindingOrigin::Redirection,
            ),
            FdBinding::new(2, Some(FdReferent::shell(2)), BindingOrigin::Redirection),
            FdBinding::new(3, Some(FdReferent::shell(21)), BindingOrigin::Redirection),
            FdBinding::closed(4, BindingOrigin::Redirection),
            FdBinding::new(5, Some(FdReferent::shell(5)), BindingOrigin::Redirection),
        ]));
        let task = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(0, Some(FdReferent::shell(10)), BindingOrigin::Redirection),
            FdBinding::new(1, Some(FdReferent::shell(11)), BindingOrigin::Redirection),
            FdBinding::new(2, Some(FdReferent::shell(12)), BindingOrigin::Redirection),
            FdBinding::new(3, Some(FdReferent::shell(13)), BindingOrigin::Redirection),
            FdBinding::new(4, Some(FdReferent::shell(14)), BindingOrigin::Redirection),
            FdBinding::new(5, Some(FdReferent::shell(15)), BindingOrigin::Redirection),
            FdBinding::new(6, Some(FdReferent::shell(16)), BindingOrigin::Redirection),
        ]));

        let layer = resumer.lending_layer();
        assert!(layer.binding(0).is_none());
        assert!(layer.binding(6).is_none());
        assert_eq!(
            layer.binding(1).expect("standard output is lent").origin,
            BindingOrigin::Lend
        );
        assert!(matches!(
            layer
                .binding(1)
                .and_then(|binding| binding.referent.as_ref()),
            Some(FdReferent::Resource(FdResource::CapturePipe(pipe)))
                if Arc::ptr_eq(pipe, &capture_identity)
        ));
        assert_eq!(
            layer.binding(2).expect("standard error is lent").origin,
            BindingOrigin::Lend
        );
        assert!(matches!(
            layer
                .binding(2)
                .and_then(|binding| binding.referent.as_ref()),
            Some(FdReferent::Shell(fd)) if *fd == 2
        ));
        assert_eq!(
            layer.binding(3).expect("fd 3 is lent").origin,
            BindingOrigin::Lend
        );
        assert!(layer.binding(4).is_some_and(|binding| {
            binding.referent.is_none() && binding.origin == BindingOrigin::Lend
        }));
        assert_eq!(
            layer.binding(5).expect("fd 5 is lent").origin,
            BindingOrigin::Lend
        );
        assert!(matches!(
            layer
                .binding(5)
                .and_then(|binding| binding.referent.as_ref()),
            Some(FdReferent::Shell(fd)) if *fd == 5
        ));

        let composed = task.push(layer);
        assert_eq!(
            raw_referent(&composed, 0),
            Some(10),
            "standard input remains the task's"
        );
        assert!(matches!(
            composed.referent(1),
            Some(FdReferent::Resource(FdResource::CapturePipe(pipe)))
                if Arc::ptr_eq(&pipe, &capture_identity)
        ));
        assert_eq!(
            composed.binding(2).expect("fd 2 is lent").origin,
            BindingOrigin::Lend
        );
        assert_eq!(raw_referent(&composed, 2), Some(2));
        assert_eq!(raw_referent(&composed, 3), Some(21));
        assert_eq!(
            composed.binding(3).expect("fd 3 is lent").origin,
            BindingOrigin::Lend
        );
        assert!(composed.binding(4).is_some_and(|binding| {
            binding.referent.is_none() && binding.origin == BindingOrigin::Lend
        }));
        assert_eq!(raw_referent(&composed, 5), Some(5));
        assert_eq!(raw_referent(&composed, 6), Some(16));
        assert_eq!(
            composed.binding(6).expect("fd 6 remains the task's").origin,
            BindingOrigin::Redirection
        );
        assert!(composed.binding(7).is_none());
        assert_eq!(raw_referent(&composed, 7), Some(7));
    }

    #[test]
    fn lending_projection_matches_generated_scopes() {
        let mut choices: Vec<[u8; 4]> = Vec::new();
        for c0 in 0..3 {
            for c1 in 0..3 {
                for c2 in 0..3 {
                    for c3 in 0..3 {
                        choices.push([c0, c1, c2, c3]);
                    }
                }
            }
        }
        let build = |choice: &[u8; 4], offset: RawFd| {
            let mut bindings = Vec::new();
            for fd in 0..=3 {
                match choice[fd as usize] {
                    0 => {}
                    1 => bindings.push(FdBinding::new(
                        fd,
                        Some(FdReferent::shell(fd + offset)),
                        BindingOrigin::Redirection,
                    )),
                    _ => bindings.push(FdBinding::closed(fd, BindingOrigin::Redirection)),
                }
            }
            DescriptorScope::new().push(BindingLayer::from_bindings(bindings))
        };
        let referent_raw = |choice: u8, fd: RawFd, offset: RawFd| match choice {
            0 => Some(fd),
            1 => Some(fd + offset),
            _ => None,
        };

        for resumer_choice in &choices {
            for task_choice in &choices {
                let resumer = build(resumer_choice, 20);
                let task = build(task_choice, 10);
                let composed = task.clone().push(resumer.lending_layer());

                assert_eq!(
                    binding_state(&composed, 0),
                    binding_state(&task, 0),
                    "standard input is never lent"
                );
                for fd in [1, 2] {
                    assert!(
                        composed
                            .binding(fd)
                            .is_some_and(|binding| binding.origin == BindingOrigin::Lend),
                        "standard output and standard error are always lent"
                    );
                    assert_eq!(
                        raw_referent(&composed, fd),
                        referent_raw(resumer_choice[fd as usize], fd, 20),
                        "the lent standard takes the resumer's effective referent"
                    );
                }
                if resumer_choice[3] == 0 {
                    assert_eq!(
                        binding_state(&composed, 3),
                        binding_state(&task, 3),
                        "an explicit descriptor absent from the resumer stays the task's"
                    );
                } else {
                    assert!(
                        composed
                            .binding(3)
                            .is_some_and(|binding| binding.origin == BindingOrigin::Lend),
                        "an explicit descriptor present in the resumer is lent"
                    );
                    assert_eq!(
                        raw_referent(&composed, 3),
                        referent_raw(resumer_choice[3], 3, 20),
                        "the lent explicit descriptor takes the resumer's referent"
                    );
                }
            }
        }
    }

    #[test]
    fn strip_capture_pipes_shadows_without_revealing() {
        test_init();
        let capture_one = CapturePipe::create(1024).expect("a capture pipe");
        let capture_two = CapturePipe::create(1024).expect("a capture pipe");
        let base = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(FdReferent::shell(13)), BindingOrigin::Redirection),
            FdBinding::new(2, Some(FdReferent::shell(2)), BindingOrigin::Redirection),
            FdBinding::new(5, Some(FdReferent::shell(14)), BindingOrigin::Redirection),
            FdBinding::new(6, Some(FdReferent::shell(15)), BindingOrigin::Redirection),
        ]));
        let scope = base.push(BindingLayer::from_bindings(vec![
            FdBinding::new(
                1,
                Some(FdReferent::capture_pipe(capture_one)),
                BindingOrigin::Redirection,
            ),
            FdBinding::new(
                5,
                Some(FdReferent::capture_pipe(capture_two)),
                BindingOrigin::Redirection,
            ),
            FdBinding::new(6, Some(FdReferent::shell(16)), BindingOrigin::Redirection),
        ]));

        let stripped = scope.strip_capture_pipes();
        assert_eq!(raw_referent(&stripped, 1), Some(1));
        assert_eq!(
            stripped.binding(1).expect("fd 1 is stripped").origin,
            BindingOrigin::Strip
        );
        assert_eq!(raw_referent(&stripped, 5), Some(5));
        assert_eq!(
            stripped.binding(5).expect("fd 5 is stripped").origin,
            BindingOrigin::Strip
        );
        assert_eq!(raw_referent(&stripped, 2), Some(2));
        assert_eq!(raw_referent(&stripped, 6), Some(16));
        assert_eq!(
            stripped.binding(6).expect("fd 6 is unchanged").origin,
            BindingOrigin::Redirection
        );
        assert!(stripped.binding(3).is_none());

        let stripped_again = stripped.strip_capture_pipes();
        assert_eq!(raw_referent(&stripped_again, 1), Some(1));
        assert_eq!(
            stripped_again
                .binding(1)
                .expect("fd 1 stays stripped")
                .origin,
            BindingOrigin::Strip
        );
        assert_eq!(raw_referent(&stripped_again, 5), Some(5));
        assert_eq!(raw_referent(&stripped_again, 6), Some(16));
        assert_eq!(
            stripped_again
                .binding(6)
                .expect("fd 6 stays unchanged")
                .origin,
            BindingOrigin::Redirection
        );
    }

    #[test]
    fn deep_stack_shadows_bubbles_and_unwinds() {
        test_init();
        let (a1, a1_fd) = descriptor_resource();
        let (a3, a3_fd) = descriptor_resource();
        let (a4, a4_fd) = descriptor_resource();
        let (b1, b1_fd) = descriptor_resource();
        let (b3, b3_fd) = descriptor_resource();
        let (c5, c5_fd) = descriptor_resource();
        let (e4, e4_fd) = descriptor_resource();
        let capture = CapturePipe::create(1024).expect("a capture pipe");
        let capture_fd = capture.write_fd();
        let capture_identity = Arc::clone(&capture);
        let capture_referent = FdReferent::capture_pipe(capture);

        let scope_a = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(a1), BindingOrigin::Redirection),
            FdBinding::new(3, Some(a3), BindingOrigin::Redirection),
            FdBinding::new(4, Some(a4), BindingOrigin::Redirection),
        ]));
        let scope_b = scope_a.push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(b1), BindingOrigin::Redirection),
            FdBinding::new(3, Some(b3), BindingOrigin::Redirection),
        ]));
        let scope_c = scope_b.push_binding(FdBinding::new(5, Some(c5), BindingOrigin::Redirection));
        let scope_d = scope_c.with_standard([
            FdReferent::shell(STDIN_FILENO),
            capture_referent,
            FdReferent::shell(STDERR_FILENO),
        ]);
        let scope_e = scope_d.push_binding(FdBinding::new(4, Some(e4), BindingOrigin::Redirection));

        assert_eq!(raw_referent(&scope_b, 1), Some(b1_fd));
        assert_eq!(raw_referent(&scope_b, 3), Some(b3_fd));
        assert_eq!(raw_referent(&scope_b, 4), Some(a4_fd));
        assert_eq!(raw_referent(&scope_a, 1), Some(a1_fd));
        assert_eq!(raw_referent(&scope_a, 3), Some(a3_fd));
        assert_eq!(raw_referent(&scope_a, 4), Some(a4_fd));

        assert_eq!(raw_referent(&scope_c, 5), Some(c5_fd));
        assert_eq!(raw_referent(&scope_c, 3), Some(b3_fd));
        assert_eq!(raw_referent(&scope_c, 4), Some(a4_fd));

        assert!(matches!(
            scope_d.referent(1),
            Some(FdReferent::Resource(FdResource::CapturePipe(pipe)))
                if Arc::ptr_eq(&pipe, &capture_identity)
        ));
        assert!(matches!(
            scope_d.referent(0),
            Some(FdReferent::Shell(fd)) if fd == 0
        ));
        assert!(matches!(
            scope_d.referent(2),
            Some(FdReferent::Shell(fd)) if fd == 2
        ));
        assert_eq!(raw_referent(&scope_d, 3), Some(b3_fd));
        assert_eq!(raw_referent(&scope_d, 4), Some(a4_fd));
        assert_eq!(raw_referent(&scope_d, 5), Some(c5_fd));

        assert_eq!(raw_referent(&scope_e, 4), Some(e4_fd));
        assert_eq!(raw_referent(&scope_e, 3), Some(b3_fd));
        assert_eq!(raw_referent(&scope_e, 5), Some(c5_fd));
        assert!(matches!(
            scope_e.referent(1),
            Some(FdReferent::Resource(FdResource::CapturePipe(pipe)))
                if Arc::ptr_eq(&pipe, &capture_identity)
        ));

        let assignment = scope_e.assignment();
        let actions = assignment.dup2s().get_actions();
        let source_of = |target: RawFd| {
            actions
                .iter()
                .find(|action| action.target == target)
                .map(|action| action.src)
        };
        assert_eq!(source_of(1), Some(capture_fd));
        assert_eq!(source_of(3), Some(b3_fd));
        assert_eq!(source_of(4), Some(e4_fd));
        assert_eq!(source_of(5), Some(c5_fd));
        assert!(
            actions
                .iter()
                .all(|action| action.target != 0 && action.target != 2),
            "standard Shell bindings are not assigned"
        );
        for superseded in [a1_fd, a3_fd, a4_fd, b1_fd] {
            assert!(
                actions.iter().all(|action| action.src != superseded),
                "a shadowed binding is not an action source"
            );
        }
    }

    #[test]
    fn realization_reads_a_source_before_it_is_overwritten() {
        let pipes = make_autoclose_pipes().expect("a pipe");
        let write_fd = pipes.write.as_raw_fd();
        let scope = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(1, Some(FdReferent::shell(3)), BindingOrigin::Alias(3)),
            FdBinding::new(3, Some(descriptor(pipes.write)), BindingOrigin::Redirection),
        ]));
        let assignment = scope.assignment();
        let actions = assignment.dup2s().get_actions();
        let read_fd3 = actions
            .iter()
            .position(|action| action.target == 1)
            .expect("fd 1 is assigned");
        let write_fd3 = actions
            .iter()
            .position(|action| action.target == 3)
            .expect("fd 3 is assigned");
        assert_eq!(actions[read_fd3].src, 3);
        assert_eq!(actions[write_fd3].src, write_fd);
        assert!(
            read_fd3 < write_fd3,
            "the read of shell fd 3 precedes writing fd 3"
        );
    }

    #[test]
    fn realization_breaks_a_cycle_with_a_temporary_descriptor() {
        let first = make_autoclose_pipes().expect("a pipe");
        let second = make_autoclose_pipes().expect("a pipe");
        let first_fd = first.write.as_raw_fd();
        let second_fd = second.write.as_raw_fd();
        let scope = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(
                first_fd,
                Some(FdReferent::shell(second_fd)),
                BindingOrigin::Alias(second_fd),
            ),
            FdBinding::new(
                second_fd,
                Some(FdReferent::shell(first_fd)),
                BindingOrigin::Alias(first_fd),
            ),
        ]));
        let assignment = scope.assignment();
        let actions = assignment.dup2s().get_actions();
        let highest = first_fd.max(second_fd);
        assert!(
            actions.iter().any(|action| action.target == first_fd),
            "the first cycle target is assigned"
        );
        assert!(
            actions.iter().any(|action| action.target == second_fd),
            "the second cycle target is assigned"
        );
        assert!(
            actions.iter().any(|action| action.src > highest),
            "a cycle is broken through a temporary descriptor"
        );
    }

    #[test]
    fn alias_recording_matches_ordered_model() {
        let root = DescriptorScope::root();
        let choices: Vec<(RawFd, RawFd)> = (0..=3)
            .flat_map(|target| (0..=3).map(move |source| (target, source)))
            .collect();
        let check = |sequence: [(RawFd, RawFd); 3]| {
            let specs: Vec<RedirectionSpec> = sequence
                .iter()
                .map(|&(target, source)| {
                    RedirectionSpec::new(target, RedirectionMode::Fd, source.to_wstring())
                })
                .collect();
            let (layer, ok) = root.redirection_layer(&specs, L!(""));
            assert!(ok);
            let scope = root.push(layer);

            let mut model = [None::<RawFd>; 4];
            model[0] = Some(0);
            model[1] = Some(1);
            model[2] = Some(2);
            let mut origins = [
                Some(BindingOrigin::Standard),
                Some(BindingOrigin::Standard),
                Some(BindingOrigin::Standard),
                None,
            ];
            for (target, source) in sequence {
                let referent = model[source as usize].unwrap_or(source);
                model[target as usize] = Some(referent);
                origins[target as usize] = Some(BindingOrigin::Alias(source));
            }

            for fd in 0..=3 {
                assert_eq!(
                    raw_referent(&scope, fd),
                    Some(model[fd as usize].unwrap_or(fd)),
                    "fd {fd} resolves the referent recorded by its last alias"
                );
                match origins[fd as usize] {
                    Some(origin) => {
                        assert_eq!(
                            scope.binding(fd).expect("a recorded alias binding").origin,
                            origin,
                            "fd {fd} keeps the origin of its last alias"
                        );
                    }
                    None => assert!(scope.binding(fd).is_none()),
                }
            }
        };

        for &first in &choices {
            for &second in &choices {
                for &third in &choices {
                    check([first, second, third]);
                }
            }
        }
    }
}
