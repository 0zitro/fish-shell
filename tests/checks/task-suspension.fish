# RUN: fish=%fish %fish %s

# A suspended job is listed as suspended and is not awaited by a wait without operands. Disowning it
# continues its evaluation in a process of its own: the remaining statement runs there, exactly
# once, and the shell keeps no entry.
set -l handle_file (mktemp)
begin
    echo first
    suspend > $handle_file
    echo second
end &
wait_suspended
set -l job (task_job_spec)
set -l listing (builtin jobs)
string match -q '*suspended*' -- $listing
echo listed_suspended=$status
set -l handle (cat $handle_file)
string match -qr "^\^[0-9]+\$" -- $handle
echo handle_shape=$status
wait
echo wait_status=$status
disown %$job 2>/dev/null
set -l detached_pid $last_pid
jobs -q
set -l suspended_job_removed $status
builtin wait $detached_pid 2>/dev/null
echo suspended_job_removed=$suspended_job_removed
# CHECK: first
# CHECK: listed_suspended=0
# CHECK: handle_shape=0
# CHECK: wait_status=0
# CHECK: second
# CHECK: suspended_job_removed=1

# resume consumes the suspension, continues the task and returns at the next point; the output of
# the resumed segment is captured by the resuming command.
begin
    echo one
    suspend > $handle_file
    echo two
    suspend > $handle_file
    echo three
end &
sleep 0.3
set -l first_handle (cat $handle_file)
set -l first_segment (resume $first_handle)
echo first_segment=(string join , -- $first_segment)
set -l second_handle (cat $handle_file)
set -l second_segment (resume $second_handle)
echo second_segment=(string join , -- $second_segment)
wait
echo resumed_to_completion=$status
# CHECK: one
# CHECK: first_segment=two
# CHECK: second_segment=three
# CHECK: resumed_to_completion=0

# The pull iterator yields each element through a fresh suspension, and resume continues the loop
# and function frames.
function task_suspension_counter
    set -l n 0
    while true
        set n (math $n + 1)
        printf '%s\n' $n
        suspend
    end
end
task_suspension_counter | while read -l value; and read -l next_handle
    echo value=$value
    test $value -ge 3; and break
    resume $next_handle
end
echo pull_done
set -l pull_job (task_job_spec)
# The counter's task is still suspended, and its continuation suspends again: dispose of the job
# rather than detach a generator that would stop at its next suspension in its own process.
kill -TERM %$pull_job 2>/dev/null
command sleep 0.05
# CHECK: value=1
# CHECK: value=2
# CHECK: value=3
# CHECK: pull_done

# The command form starts the source as a task and does not block the shell; resume moves the
# produced elements and writes the next handle as the last word.
set -l generator (suspend 'begin; for n in 1 2 3; echo item $n; suspend; end; end')
set -l generator_job (task_job_spec)
set -l data (resume $generator)
echo count=(count $data) last_is_handle=(string match -qr "^\^[0-9]+\$" -- $data[-1]; echo $status)
set -l next $data[-1]
set -l more (resume $next)
echo more_count=(count $more) more_last_is_handle=(string match -qr "^\^[0-9]+\$" -- $more[-1]; echo $status)
# The source's continuation suspends again, which a detached process would take as a process stop:
# dispose of the job rather than detach it.
kill -TERM %$generator_job 2>/dev/null
command sleep 0.05
# CHECK: count=2 last_is_handle=0
# CHECK: more_count=2 more_last_is_handle=0

# A command-form source that blocks on the recorded standard input receives the resuming command's
# input, and the handle exists before the source runs to the read.
set -l reader (suspend 'begin; read -l line; echo got $line; end')
printf 'hello\n' | resume $reader
echo fed_status=$status
# CHECK: got hello
# CHECK: fed_status=0

# The suspended task's descriptor input is the one it was launched with: resume does not feed the
# resuming command's input to the task.
set -l input_file (mktemp)
printf 'one\ntwo\n' >$input_file
begin
    read -l first_line
    suspend > $handle_file
    read -l second_line
    echo lines=$first_line,$second_line
end < $input_file &
sleep 0.3
set -l input_handle (cat $handle_file)
printf 'other\n' | resume $input_handle
wait
echo input_lines_status=$status
command rm -f $input_file
# CHECK: lines=one,two
# CHECK: input_lines_status=0

# A suspension point's status is the suspended task's status there; resume returns the status of
# the point at which it next stops, and completion returns the task's exit status.
begin
    false
    suspend > $handle_file
    false
    suspend > $handle_file
    exit 7
end &
sleep 0.3
set -l status_job (task_job_spec)
wait %$status_job
echo wait_point=$status
set -l status_handle (cat $handle_file)
resume $status_handle
echo resume_point=$status
set -l status_handle2 (cat $handle_file)
resume $status_handle2
echo resume_completion=$status
wait
echo status_waited=$status
# CHECK: wait_point=1
# CHECK: resume_point=1
# CHECK: resume_completion=7
# CHECK: status_waited=7

# A recorded descriptor above 2 is a task-local descriptor: the resumed task receives the
# resuming command's descriptor 5.
begin
    echo first
    suspend > $handle_file
    echo bound_output >&5
end &
sleep 0.3
set -l bound_handle (cat $handle_file)
resume $bound_handle 5>| command sort
echo bound_output_status=$status
set -l bound_input_file (mktemp)
echo bound_input_line >$bound_input_file
begin
    echo first
    suspend > $handle_file
    read -l bound_line <&5
    echo bound_line=$bound_line
end &
sleep 0.3
set -l bound_input_handle (cat $handle_file)
resume $bound_input_handle 5<$bound_input_file
echo bound_input_status=$status
wait
command rm -f $bound_input_file
# CHECK: first
# CHECK: bound_output
# CHECK: bound_output_status=0
# CHECK: first
# CHECK: bound_line=bound_input_line
# CHECK: bound_input_status=0

# Two tasks hold independent descriptor 5 entries.
set -l first_file (mktemp)
set -l second_file (mktemp)
begin
    echo first_task >&5
end 5>$first_file &
begin
    echo second_task >&5
end 5>$second_file &
wait
echo first=(cat $first_file) second=(cat $second_file)
command rm -f $first_file $second_file
# CHECK: first=first_task second=second_task

# A handle is consumed by resume; a consumed suspension and an unknown handle are distinct.
begin
    echo first
    suspend > $handle_file
end &
sleep 0.3
set -l consumed_handle (cat $handle_file)
resume $consumed_handle >/dev/null
resume $consumed_handle 2>&1 | command grep -q consumed
echo consumed=$status
resume ^999 2>&1 | command grep -q 'denotes no suspension'
echo unknown=$status
# CHECK: first
# CHECK: consumed=0
# CHECK: unknown=0

# A failed invocation naming a task's handle leaves the handle usable.
begin
    echo first
    suspend > $handle_file
end &
sleep 0.3
set -l retry_handle (cat $handle_file)
resume $retry_handle 9>/no_such_dir_xyzzy/x 2>/dev/null
echo retry_failure=$status
resume $retry_handle
echo retry_resume=$status
command rm -f $handle_file
# CHECK: first
# CHECK: retry_failure=1
# CHECK: retry_resume=0
# CHECKERR: warning: An error occurred while redirecting file '/no_such_dir_xyzzy/x'
# CHECKERR: warning: Path '/no_such_dir_xyzzy' does not exist

# A task job acquires the job-control state: bg resumes it and returns, fg resumes it and waits,
# and neither moves the terminal's foreground process group.
status job-control full
begin
    echo bg_first
    suspend > $handle_file
    echo bg_second
end &
sleep 0.3
set -l bg_job (task_job_spec)
set -l bg_handle (cat $handle_file)
bg $bg_handle 2>/dev/null
echo bg_status=$status
builtin wait
echo bg_wait=$status
begin
    echo fg_first
    suspend > $handle_file
    echo fg_second
end &
sleep 0.3
set -l fg_job (task_job_spec)
set -l fg_handle (cat $handle_file)
fg $fg_handle 2>/dev/null
echo fg_status=$status
jobs -q
echo fg_job_gone=$status
# CHECK: bg_first
# CHECK: bg_status=0
# CHECK: bg_second
# CHECK: bg_wait=0
# CHECK: fg_first
# CHECK: {{.*}}fg_second
# CHECK: fg_status=0
# CHECK: fg_job_gone=1

# The stop and continue signals act on a job's tasks: SIGSTOP suspends them, SIGCONT resumes them.
begin
    sleep 0.3
    echo stop_done
end &
sleep 0.1
set -l stop_job (task_job_spec)
set -l stop_handle (jobs -i %$stop_job)
kill -STOP $stop_handle
sleep 0.1
set -l stopped_listing (builtin jobs)
string match -q '*suspended*' -- $stopped_listing
echo stopped_listing=$status
kill -CONT $stop_handle
builtin wait
echo continued=$status
# CHECK: stopped_listing=0
# CHECK: stop_done
# CHECK: continued=0

# Another signal terminates the job, and the job's status records the signal.
begin
    sleep 0.3
    echo never
end &
sleep 0.1
set -l term_job (task_job_spec)
set -l term_handle (jobs -i %$term_job)
kill -TERM $term_handle
wait $term_handle
echo terminated=$status
# CHECK: terminated=143

# disown continues a suspended task's evaluation in a process of its own: the remaining statement
# runs there exactly once, the entry leaves the shell, and the pid the shell records names a live
# process that the wait joins.
set -l detach_dir (mktemp -d)
command mkfifo $detach_dir/gate
command rm -f $handle_file
begin
    echo disowned_first
    suspend > $handle_file
    read -l detach_gate < $detach_dir/gate
    echo disowned_second
end &
wait_suspended
set -l disowned_handle (cat $handle_file)
disown $disowned_handle 2>/dev/null
set -l disown_status $status
set -l detached_pid $last_pid
echo disown_status=$disown_status
test -n "$detached_pid"; and echo detached_pid_given=0
test "$detached_pid" != "$fish_pid"; and echo detached_pid_differs=0
command kill -0 $detached_pid; and echo detached_pid_alive=0
jobs -q
echo disown_jobs=$status
resume $disowned_handle 2>/dev/null
test $status -ne 0; and echo disown_handle_fails=0
echo open > $detach_dir/gate
builtin wait $detached_pid
echo joined=$status
command rm -rf $detach_dir
command rm -f $handle_file
# CHECK: disowned_first
# CHECK: disown_status=0
# CHECK: detached_pid_given=0
# CHECK: detached_pid_differs=0
# CHECK: detached_pid_alive=0
# CHECK: disown_jobs=1
# CHECK: disown_handle_fails=0
# CHECK: disowned_second
# CHECK: joined=0

# The session task keeps the process-level behaviour: suspend stops the shell process.  The
# process identifier is captured while the job is stopped.
$fish --no-config -c 'suspend' &
sleep 0.5
set -l session_listing (builtin jobs)
string match -q '*stopped*' -- $session_listing
echo session_stopped=$status
set -l session_pid (builtin jobs -lp %1)
kill -CONT $session_pid
# The status wait below must not sample the job while the shell still records it as stopped: after
# the continuation, that record changes only when a child-status pass reaps the continuation event,
# and the shell makes such a pass only while it waits on a child.  This external foreground command
# is a deliberate barrier: its own wait scans every child and consumes the session job's
# continuation (and exit) before the wait below resolves the pid.  A builtin would run in-process
# and force no pass.  Fish's side of this is the pass above; the remaining premise is the
# OS kernel's: that a continued child's wait status is made available when SIGCONT is
# delivered, not only when the child is next scheduled.
command sh -c 'exit 0'
wait $session_pid
echo session_resumed=$status
# CHECK: session_stopped=0
# CHECK: session_resumed=0

# A process job keeps the job-control contract: fg reports success when it resumed the job, not
# the job's exit status.
status job-control full
sh -c 'sleep 0.2; exit 3' &
sleep 0.1
set -l process_pid (builtin jobs -lp %1)
kill -STOP $process_pid
sleep 0.1
fg $process_pid 2>/dev/null
echo process_fg_resumed=$status
# CHECK: {{.*}}process_fg_resumed=0

# With job control disabled, a task-only job is not a job-control job either.
$fish --no-config -c 'begin; sleep 0.1; end & fg %1' 2>&1 | command grep -q 'not under job control'
echo disabled_fg=$status
$fish --no-config -c 'begin; sleep 0.1; end & bg %1' 2>&1 | command grep -q 'not under job control'
echo disabled_bg=$status
# CHECK: disabled_fg=0
# CHECK: disabled_bg=0
