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
    use super::{BindingLayer, BindingOrigin, DescriptorScope, FdBinding, FdReferent, OutputSink};
    use crate::fds::make_autoclose_pipes;
    use crate::io::CapturePipe;
    use crate::redirection::{RedirectionMode, RedirectionSpec};
    use crate::tests::prelude::*;
    use fish_widestring::L;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::sync::Arc;

    fn descriptor(owned: OwnedFd) -> FdReferent {
        FdReferent::descriptor(Arc::new(owned))
    }

    #[test]
    fn lookup_shadows_and_distinguishes_closed_from_unbound() {
        let base = DescriptorScope::new().push(BindingLayer::from_bindings(vec![
            FdBinding::new(3, Some(FdReferent::shell(1)), BindingOrigin::Alias(1)),
            FdBinding::closed(4, BindingOrigin::Redirection),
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
        assert_eq!(top.referent(5).map(|referent| referent.raw_fd()), Some(5));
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
                Some(FdReferent::capture_pipe(capture_pipe)),
                BindingOrigin::Redirection,
            ),
            FdBinding::new(4, Some(FdReferent::shell(4)), BindingOrigin::Alias(4)),
            FdBinding::closed(5, BindingOrigin::Redirection),
        ]));

        assert!(matches!(scope.output_sink(1), OutputSink::Descriptor(fd) if fd == write_fd));
        assert!(matches!(scope.output_sink(3), OutputSink::Buffer(_)));
        assert!(matches!(scope.output_sink(4), OutputSink::Descriptor(4)));
        assert!(matches!(scope.output_sink(5), OutputSink::Discard));
        assert!(matches!(scope.output_sink(6), OutputSink::Discard));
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
        assert_eq!(actions.len(), 2);
        assert!(
            actions.iter().any(|action| action.src > highest),
            "a cycle is broken through a temporary descriptor"
        );
    }
}
