# RUN: fish=%fish %fish %s

# Return the job spec of the most recently started job.
function task_job_spec
    set -l lines (builtin jobs)
    string replace -r '^([0-9]+)\t.*' '$1' -- $lines[1]
end

# Return the job spec of the job whose command line contains the given text.
function job_spec_of
    set -l lines (builtin jobs)
    set -l matching (string match -r -- '^[0-9]+\t.*'$argv[1] $lines)
    string replace -r '^([0-9]+)\t.*' '$1' -- $matching[1]
end

# Return the identities of the job whose spec is given: its task handles when it has a task stage,
# otherwise its process identifiers.
function job_targets
    set -l identities (jobs -i $argv[1])
    set -l handles (string match -r '^\^[0-9]+$' -- $identities)
    if set -q handles[1]
        printf '%s\n' $handles
    else
        printf '%s\n' $identities
    end
end

# Return a fifo path through which a task and the session synchronize.
function task_fifo
    set -l path (mktemp -u)
    command mkfifo $path
    echo $path
end

set -g handle_file (mktemp)
status job-control full

# A stop signal through a suspension handle suspends the task job's evaluation: the job reports
# suspended, a wait without operands does not await it, and SIGCONT resumes it to completion.
begin
    echo stop_first
    suspend > $handle_file
    echo stop_second
end &
sleep 0.3
set -l stop_job (task_job_spec)
set -l stop_targets (job_targets %$stop_job)
set -l stop_handle (cat $handle_file)
kill -STOP $stop_handle
echo stop_status=$status
set -l stop_listing (builtin jobs)
string match -q '*suspended*' -- $stop_listing
echo stop_listed=$status
wait
echo stop_bare_wait=$status
kill -CONT $stop_handle
echo cont_status=$status
wait $stop_targets
echo stop_waited=$status
# CHECK: stop_first
# CHECK: stop_status=0
# CHECK: stop_listed=0
# CHECK: stop_bare_wait=0
# CHECK: cont_status=0
# CHECK: stop_second
# CHECK: stop_waited=0

# A job-level resume through a handle continues the task to its next suspension point, which writes
# the next handle; repeating the cycle resumes the same evaluation without replaying a segment.
begin
    for n in 1 2 3
        echo cycle$n
        suspend > $handle_file
    end
    echo cycle_end
end &
sleep 0.3
set -l cycle_job (task_job_spec)
set -l cycle_targets (job_targets %$cycle_job)
for n in 1 2 3
    set -l cycle_handle (cat $handle_file)
    bg $cycle_handle 2>/dev/null
    echo cycle_bg$n=$status
    sleep 0.2
end
wait $cycle_targets
echo cycle_wait=$status
# CHECK: cycle1
# CHECK: cycle_bg1=0
# CHECK: cycle2
# CHECK: cycle_bg2=0
# CHECK: cycle3
# CHECK: cycle_bg3=0
# CHECK: cycle_end
# CHECK: cycle_wait=0

# A job-level resume through a handle ends the suspension: a later resume cannot replay the
# evaluation, and the task's tail runs exactly once.
begin
    echo job_resume_once
    suspend > $handle_file
    echo job_resume_twice
end &
sleep 0.3
set -l resumed_handle (cat $handle_file)
bg $resumed_handle 2>/dev/null
echo job_resume_bg=$status
wait
echo job_resume_wait=$status
resume $resumed_handle 2>/dev/null
echo job_resume_again=$status
set -l resumed_tail (printf '%s\n' job_resume_twice | string match -r 'job_resume_twice')
echo job_resume_tail=(count $resumed_tail)
# CHECK: job_resume_once
# CHECK: job_resume_bg=0
# CHECK: job_resume_twice
# CHECK: job_resume_wait=0
# CHECK: job_resume_again=1
# CHECK: job_resume_tail=1

# A terminate signal through a handle discards the task and signals its foreground child; the job's
# status records the signal and the child is reaped before the entry leaves the table.
begin
    command sleep 5
    echo term_never
end &
sleep 0.1
set -l term_job (task_job_spec)
set -l term_targets (job_targets %$term_job)
set -l child_pids (builtin jobs -p)
set -l child $child_pids[1]
string match -qr '^[0-9]+$' -- $child
echo term_child_found=$status
kill -TERM $term_targets
echo term_signal=$status
wait $term_targets
echo term_wait=$status
command kill -0 $child 2>/dev/null
echo term_child_reaped=$status
# CHECK: term_child_found=0
# CHECK: term_signal=0
# CHECK: term_wait=143
# CHECK: term_child_reaped=1

# A running `&` job started inside a task is outside the task's evaluation closure: terminating the
# task leaves the job running, and a later wait collects its own status.
set -l child_marker (mktemp)
command rm -f $child_marker
set -l child_ready (task_fifo)
begin
    command sh -c 'sleep 0.3; echo child > '$child_marker 2>/dev/null &
    echo ready > $child_ready
    command sleep 5
end &
command sh -c 'read ready < '$child_ready
set -l outer_job (job_spec_of 'command sleep 5')
set -l outer_targets (job_targets %$outer_job)
kill -TERM $outer_targets
wait $outer_targets
echo closure_parent=$status
wait
echo closure_wait=$status
test -e $child_marker
echo closure_child=$status
command rm -f $child_ready $child_marker
# CHECK: closure_parent=143
# CHECK: closure_wait=0
# CHECK: closure_child=0

# A `&` job that already finished when its starting task is terminated is not part of the closure
# either: it remains in the job table and wait collects its status.
set -l finished_marker (mktemp)
command rm -f $finished_marker
set -l finished_ready (task_fifo)
begin
    command sh -c 'echo child > '$finished_marker 2>/dev/null &
    command sh -c 'while [ ! -e '$finished_marker' ]; do sleep 0.01; done'
    echo ready > $finished_ready
    command sleep 5
end &
command sh -c 'read ready < '$finished_ready
set -l finished_outer (job_spec_of 'command sleep 5')
set -l finished_targets (job_targets %$finished_outer)
kill -TERM $finished_targets
wait $finished_targets
echo closure_finished_parent=$status
wait
echo closure_finished_wait=$status
test -e $finished_marker
echo closure_finished_child=$status
command rm -f $finished_ready $finished_marker
# CHECK: closure_finished_parent=143
# CHECK: closure_finished_wait=0
# CHECK: closure_finished_child=0

# A job spec names the group root, not a nested job that shares its user-visible id: once the root
# entry is terminated, the spec resolves the root's completion, and a nested child that survived
# the closure is not addressable through it.
set -l stubborn_ready (task_fifo)
begin
    command sh -c 'trap "" TERM; echo ready > '$stubborn_ready'; while :; do sleep 0.1; done'
end &
set -l stubborn_root (job_spec_of 'end &')
command sh -c 'read ready < '$stubborn_ready
set -l stubborn_targets (job_targets %$stubborn_root)
kill -TERM $stubborn_targets
echo root_terminated=$status
wait $stubborn_targets
echo root_completion=$status
set -l stubborn_pids (builtin jobs -p)
command kill -0 $stubborn_pids[1]
echo nested_survived=$status
builtin kill -KILL $stubborn_pids[1]
wait
command kill -0 $stubborn_pids[1] 2>/dev/null
echo nested_gone=$status
command rm -f $stubborn_ready
# CHECK: root_terminated=0
# CHECK: root_completion=143
# CHECK: nested_survived=0
# CHECK: nested_gone=1

# A stop signal on a task stops its evaluation but not a `&` job it started: while the task is
# suspended the child keeps running, and after the task is continued and terminated the child
# completes and wait collects it.
set -l stop_child_marker (mktemp)
command rm -f $stop_child_marker
set -l stop_ready (task_fifo)
begin
    command sh -c 'sleep 0.5; echo child > '$stop_child_marker 2>/dev/null &
    echo ready > $stop_ready
    command sleep 5
end &
command sh -c 'read ready < '$stop_ready
set -l stop_outer_job (job_spec_of 'command sleep 5')
set -l stop_outer_targets (job_targets %$stop_outer_job)
kill -STOP $stop_outer_targets
sleep 0.2
test -e $stop_child_marker
echo stop_child_running=$status
kill -CONT $stop_outer_targets
kill -TERM $stop_outer_targets
wait $stop_outer_targets
echo stop_child_parent=$status
wait
echo stop_child_wait=$status
test -e $stop_child_marker
echo stop_child_done=$status
command rm -f $stop_ready $stop_child_marker
# CHECK: stop_child_running=1
# CHECK: stop_child_parent=143
# CHECK: stop_child_wait=0
# CHECK: stop_child_done=0

# Process-exit handlers fire while a read operation blocks the session task; the read then resumes at
# the descriptor rather than being re-run.
sleep 0.1 &
set -l exit_pid $last_pid
function read_exit_cb --on-process-exit $exit_pid
    echo handler_during_read
end
command sh -c 'sleep 0.2; echo piped' | read -l read_line
echo read_line=$read_line
functions -e read_exit_cb
# CHECK: handler_during_read
# CHECK: read_line=piped

# A signal handler fires while a wait operation blocks the waiting task, and the wait still observes
# every job it started.
function usr1_cb --on-signal USR1
    echo handler_during_wait
end
command sh -c 'sleep 0.2; kill -USR1 '$fish_pid &
sleep 0.4 &
wait
echo wait_status=$status
functions -e usr1_cb
# CHECK: handler_during_wait
# CHECK: wait_status=0

# A job whose only live stage is a stopped process stage reports suspended even when its task stages
# finished, and a wait without operands does not await it.
begin; end | command sleep 5 &
sleep 0.2
set -l mixed_job (task_job_spec)
set -l mixed_targets (job_targets %$mixed_job)
set -l mixed_pid (builtin jobs -p)
kill -STOP $mixed_pid
sleep 0.1
set -l mixed_listing (builtin jobs)
string match -q '*suspended*' -- $mixed_listing
echo mixed_stopped=$status
wait -n
echo mixed_wait=$status
kill -CONT $mixed_targets
kill -TERM $mixed_targets
sleep 0.1
builtin jobs -q
echo mixed_gone=$status
command rm -f $handle_file
# CHECK: mixed_stopped=0
# CHECK: mixed_wait=0
# CHECK: mixed_gone=1
