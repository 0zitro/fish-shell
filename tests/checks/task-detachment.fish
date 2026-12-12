# RUN: fish=%fish %fish %s

# Detachment by processification: a disowned suspended task continues in a process of its own.
#
# Each arm synchronises through the suspension the job listing reports, through the handle the
# suspending task writes, and through a rendezvous the two processes open against each other, so an
# assertion never depends on the two processes' interleaving and no arm polls. The assertions state
# the invariants the operation must establish: exactly-once continuation, one-way namespaces, a
# faithful hand-over of identity, retained task-local data, a process-level `suspend`, and ordinary
# status aggregation for the children the shell reaps.

# The created pid is a join. A bare wait observes no job of the child's and does not consume the
# join while the child runs; the joining wait collects the evaluation's status; a second wait
# resolves the pid as one that names nothing; `--emit` writes the identity and the status.
set -l join_dir (mktemp -d)
command mkfifo $join_dir/gate
begin
    suspend > $join_dir/handle
    read -l join_gate < $join_dir/gate
    false
end &
wait_suspended
disown (cat $join_dir/handle) 2>/dev/null
set -l join_pid $last_pid
builtin wait
echo bare_wait=$status
echo open > $join_dir/gate
builtin wait --emit $join_pid >$join_dir/emit
set -l emit_status $status
builtin wait $join_pid 2>/dev/null
set -l second_status $status
builtin wait 2147483646 2>/dev/null
set -l control_status $status
set -l emit_identity (command sed -n 1p $join_dir/emit)
set -l emit_status_line (command sed -n 2p $join_dir/emit)
echo emit_status=$emit_status
echo emit_lines=(count (command cat $join_dir/emit))
set -l emit_pid_ok 1
test "$emit_identity" = "$join_pid"; and set emit_pid_ok 0
set -l emit_status_ok 1
test "$emit_status_line" = 1; and set emit_status_ok 0
echo emit_pid_ok=$emit_pid_ok
echo emit_status_ok=$emit_status_ok
test $second_status = $control_status; and echo second_wait_is_missing=0
command rm -rf $join_dir
# CHECK: bare_wait=0
# CHECK: emit_status=1
# CHECK: emit_lines=2
# CHECK: emit_pid_ok=0
# CHECK: emit_status_ok=0
# CHECK: second_wait_is_missing=0

# The created process is the process's own evaluation. Its task-local data is the continuation's,
# its store holds none of the shell's jobs, suspensions or wait handles, its `$fish_pid` is its own,
# its job-control mode is the shell's, and it is a process group of its own that does not own the
# terminal. The carried entry has no job spec: naming its parent's spec resolves to nothing.
set -l ns_dir (mktemp -d)
command mkfifo $ns_dir/ready
set -g detach_parent_pid $fish_pid
set -g detach_parent_mode (job_control_mode)
begin
    command sleep 0.05 &
    set -g detach_inner_pid $last_pid
    false
    suspend > $ns_dir/handle
    set -l resumed_status $status
    set -l resumed_pid $last_pid
    set -l retained 1
    test $resumed_status = 1 -a "$resumed_pid" = "$detach_inner_pid"; and set retained 0
    set -l pid_differs 1
    test "$fish_pid" != "$detach_parent_pid"; and set pid_differs 0
    set -l mode_copied 1
    test (job_control_mode) = "$detach_parent_mode"; and set mode_copied 0
    set -l jobs_out (builtin jobs)
    set -l jobs_empty 1
    test -z "$jobs_out"; and set jobs_empty 0
    set -l spec_unlisted 1
    set -l spec (command cat $ns_dir/spec)
    builtin jobs -q %$spec 2>/dev/null; or set spec_unlisted 0
    set -l handle_invalid 1
    resume (command cat $ns_dir/handle) >/dev/null 2>&1; or set handle_invalid 0
    set -l own_group 1
    test (string trim -- (command ps -o pgid= -p $fish_pid)) = "$fish_pid"; and set own_group 0
    set -l tpgid_differs 1
    test (string trim -- (command ps -o tpgid= -p $fish_pid)) != "$fish_pid"; and set tpgid_differs 0
    printf 'retained=%s\n' $retained >$ns_dir/report
    printf 'pid_differs=%s\n' $pid_differs >>$ns_dir/report
    printf 'mode_copied=%s\n' $mode_copied >>$ns_dir/report
    printf 'jobs_empty=%s\n' $jobs_empty >>$ns_dir/report
    printf 'spec_unlisted=%s\n' $spec_unlisted >>$ns_dir/report
    printf 'handle_invalid=%s\n' $handle_invalid >>$ns_dir/report
    printf 'own_group=%s\n' $own_group >>$ns_dir/report
    printf 'tpgid_differs=%s\n' $tpgid_differs >>$ns_dir/report
    echo report > $ns_dir/ready
end &
set -l ns_spec (task_job_spec)
printf '%s\n' $ns_spec >$ns_dir/spec
wait_suspended
disown (cat $ns_dir/handle) 2>/dev/null
set -l ns_pid $last_pid
read -l ns_ready < $ns_dir/ready
echo report_ready=$status
builtin wait $ns_pid 2>/dev/null
echo report_join=$status
command cat $ns_dir/report
command rm -rf $ns_dir
# CHECK: report_ready=0
# CHECK: report_join=0
# CHECK: retained=0
# CHECK: pid_differs=0
# CHECK: mode_copied=0
# CHECK: jobs_empty=0
# CHECK: spec_unlisted=0
# CHECK: handle_invalid=0
# CHECK: own_group=0
# CHECK: tpgid_differs=0

# `suspend` in the detached process stops the process and writes no handle; SIGCONT continues the
# evaluation, which then completes exactly once. A stop has no event a parent can join, so the state
# is read once after the rendezvous that puts the child at the statement before it.
set -l stop_dir (mktemp -d)
command mkfifo $stop_dir/started
begin
    suspend > $stop_dir/handle
    echo started > $stop_dir/started
    suspend
    echo resumed > $stop_dir/resumed
    echo stopped_then_continued
end &
wait_suspended
disown (cat $stop_dir/handle) 2>/dev/null
set -l stop_pid $last_pid
read -l stop_started < $stop_dir/started
sleep 0.1
set -l stopped 1
string match -q 'T*' -- (string trim -- (command ps -o stat= -p $stop_pid))
and set stopped 0
echo child_stopped=$stopped
command kill -CONT $stop_pid
builtin wait $stop_pid
echo stopped_join=$status
set -l resumed 1
test -s $stop_dir/resumed; and set resumed 0
echo stop_resumed=$resumed
command rm -rf $stop_dir
# CHECK: child_stopped=0
# CHECK: stopped_then_continued
# CHECK: stopped_join=0
# CHECK: stop_resumed=0

# A continuation stopped inside its own job keeps the evaluation: the child process it was waiting
# for is continued at the detach and its status is forwarded, so the job completes with its ordinary
# status and the continuation's next statement sees it. The pause lets the task reach the nested job
# before it is stopped; the join is the event, because the parent reports that status only while it
# services the evaluation it carried.
set -l fwd_dir (mktemp -d)
begin
    command sleep 0.2
    echo carried=$status > $fwd_dir/report
end &
set -l fwd_spec (task_job_spec)
sleep 0.1
set -l fwd_handle (jobs -i %$fwd_spec)
kill -STOP $fwd_handle
disown $fwd_handle 2>/dev/null
set -l fwd_pid $last_pid
builtin wait $fwd_pid 2>/dev/null
echo carried_forwarded=$status
command cat $fwd_dir/report
command rm -rf $fwd_dir
# CHECK: carried_forwarded=0
# CHECK: carried=0

# Universal variables are shared through the file protocol in both directions while the rest of the
# store is the process's own copy. The continuation inherits the shell's table; a process observes
# another's write at its next sync, which a job with an external process provides.
set -l uvar_dir (mktemp -d)
command mkfifo $uvar_dir/ready
set -U detach_shared shared_before
set -U detach_parent_only parent_after
begin
    suspend > $uvar_dir/handle
    command true
    set -U detach_shared shared_child
    set -U detach_child_only child_only
    set -g detach_plain plain_child
    set -l saw_parent 1
    set -qU detach_parent_only; and test "$detach_parent_only" = parent_after; and set saw_parent 0
    printf 'child_saw_parent=%s\n' $saw_parent >$uvar_dir/report
    echo report > $uvar_dir/ready
end &
wait_suspended
disown (cat $uvar_dir/handle) 2>/dev/null
set -l uvar_pid $last_pid
read -l uvar_ready < $uvar_dir/ready
echo child_report_ready=$status
builtin wait $uvar_pid 2>/dev/null
# The shell observes the continuation's universal write only at a sync, which a job with an external
# process performs; a builtin's completion forces none.
command sh -c 'exit 0'
set -l sees_child 1
set -qU detach_shared; and test "$detach_shared" = shared_child; and set sees_child 0
echo parent_sees_child=$sees_child
set -l plain_isolated 1
set -q detach_plain; or set plain_isolated 0
echo child_plain_isolated=$plain_isolated
command cat $uvar_dir/report
set -eU detach_shared detach_child_only detach_parent_only
command rm -rf $uvar_dir
# CHECK: child_report_ready=0
# CHECK: parent_sees_child=0
# CHECK: child_plain_isolated=0
# CHECK: child_saw_parent=0

# A detached process outlives the shell that created it: the shell's script ends while the child
# waits for this check's rendezvous, so a shell that waited for the child would not return at all.
# The check then opens the rendezvous and observes the child's completion.
set -l live_dir (mktemp -d)
command mkfifo $live_dir/gate $live_dir/done
set -l live_script $live_dir/script
printf '%s\n' \
    'set -g live_dir $argv[1]' \
    'begin' \
    '    suspend > $live_dir/handle' \
    '    read -l live_gate < $live_dir/gate' \
    '    echo $fish_pid > $live_dir/child_pid' \
    '    echo finished > $live_dir/done' \
    'end &' \
    'wait_suspended' \
    'disown (cat $live_dir/handle) 2>/dev/null' \
    'echo $last_pid > $live_dir/pid' \
    'exit 0' >$live_script
$fish $live_script $live_dir
set -l inner_exit $status
echo open > $live_dir/gate
read -l live_done < $live_dir/done
set -l outlived 1
test "$live_done" = finished; and set outlived 0
set -l child_pid (command cat $live_dir/child_pid)
set -l identity 1
test -n "$child_pid" -a "$child_pid" != "$fish_pid"; and set identity 0
echo inner_exit=$inner_exit
echo outlived=$outlived
echo child_identity=$identity
# The process belongs to the shell that created it: this shell has no record to join it by.
builtin wait 2147483646 2>/dev/null
set -l unjoinable_control $status
builtin wait $child_pid 2>/dev/null
set -l unjoinable_status $status
test $unjoinable_status = $unjoinable_control; and echo unjoinable=0
command rm -rf $live_dir
# CHECK: inner_exit=0
# CHECK: outlived=0
# CHECK: child_identity=0
# CHECK: unjoinable=0

# The operation is closed under itself: the detached process is a fish evaluation, so it can hold a
# task, suspend it, detach it and join the process it creates.
set -l nested_dir (mktemp -d)
set -g detach_nested_dir $nested_dir
begin
    suspend > $nested_dir/handle
    begin
        suspend > $detach_nested_dir/inner_handle
        echo inner_ran > $detach_nested_dir/inner_out
    end &
    wait_suspended
    disown (cat $detach_nested_dir/inner_handle) 2>/dev/null
    set -l inner_pid $last_pid
    builtin wait $inner_pid
    echo nested_join=$status > $detach_nested_dir/nested
end &
wait_suspended
disown (cat $nested_dir/handle) 2>/dev/null
set -l nested_pid $last_pid
builtin wait $nested_pid
echo outer_join=$status
command cat $nested_dir/nested
set -l inner_out (command cat $nested_dir/inner_out)
echo inner_out=$inner_out
command rm -rf $nested_dir
# CHECK: outer_join=0
# CHECK: nested_join=0
# CHECK: inner_out=inner_ran
