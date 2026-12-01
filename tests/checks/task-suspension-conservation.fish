# RUN: %fish %s

# Conservation over an operation corpus: every suspension form, run repeatedly in a rotating order,
# must leave no job entry, no suspension effect, no leaked descriptor and no unreaped child. The
# corpus is the point: a cleanup ordering that leaks only when a kill follows a disown, or a
# reaping defect that appears when a completed producer is collected after its consumer, is caught
# by the sequence rather than by one job's lifecycle.
#
# The oracle is the recorded baseline of the shell's own descriptors and children plus each form's
# stated effect, never an internal counter.

function job_spec
    set -l lines (builtin jobs)
    string replace -r '^([0-9]+)\t.*' '$1' -- $lines[1]
end

# Wait for `path` to be written, within a bounded number of scheduler pumps.
function settle_file
    for attempt in (seq 200)
        test -s $argv[1]
        and return 0
        sleep 0.01
    end
    return 1
end

# Wait until the job table reports the stopped state the kill forms act on.
function settle_suspended
    for attempt in (seq 200)
        builtin jobs | string match -q '*suspended*'
        and return 0
        sleep 0.01
    end
    echo "settle_suspended diag: $(builtin jobs | string join '; ')" >&2
    return 1
end

# A suspended task resumed to completion; its resumed segment records the effect.
function form_task_resume
    set -g form_handle (mktemp)
    set -g form_trace (mktemp)
    command rm -f $form_handle $form_trace
    begin
        suspend >$form_handle
        echo resumed >>$form_trace
    end &
    set -l spec (job_spec)
    settle_file $form_handle
    resume (cat $form_handle) >/dev/null
    builtin wait %$spec 2>/dev/null
    set -l waited $status
    test $waited = 0; and string match -q resumed (cat $form_trace)
end

# A suspended task terminated before it resumes; the job records the signal's status.
function form_task_killed
    set -g form_handle (mktemp)
    command rm -f $form_handle
    begin
        suspend >$form_handle
    end &
    set -l spec (job_spec)
    settle_file $form_handle
    settle_suspended
    or return 1
    builtin kill -TERM %$spec
    builtin wait %$spec 2>/dev/null
    set -l waited $status
    test $waited = 143
end

# A suspended task that started a child process, terminated: the closure's child is signalled and
# reaped, and the job records the signal's status.
function form_task_child_killed
    set -g form_handle (mktemp)
    command rm -f $form_handle
    begin
        command sleep 5 &
        suspend >$form_handle
    end &
    set -l spec (job_spec)
    settle_file $form_handle
    settle_suspended
    or return 1
    # The `&` child's frame is popped, so it is not in the terminated closure: it survives the
    # parent's termination and stays tracked, and this form collects it after asserting that.
    set -l child_spec
    for candidate in (builtin jobs | string replace -r '^([0-9]+)\t.*' '$1')
        test (builtin jobs -p %$candidate 2>/dev/null | count) -gt 0
        and set child_spec $candidate
    end
    builtin kill -TERM %$spec
    builtin wait %$spec 2>/dev/null
    set -l parent_status $status
    # The child survives as a tracked job; its wait handle is the process identifier, whose recorded
    # status outlives the entry, while a job spec is waitable only while the entry exists, so the
    # collection does not race the entry's removal.
    set -l tracked 1
    builtin jobs -q %$child_spec 2>/dev/null
    or set tracked 0
    set -l child_pid (builtin jobs -lp %$child_spec 2>/dev/null)
    builtin kill -TERM $child_pid 2>/dev/null
    builtin wait $child_pid 2>/dev/null
    set -l child_status $status
    test $parent_status = 143 -a -n "$child_pid" -a $tracked = 1 -a $child_status = 143
    or begin
        echo "child form: parent=$parent_status child_spec=[$child_spec] child_pid=[$child_pid] tracked=$tracked child_status=$child_status" >&2
        return 1
    end
    return 0
end

# A suspended task disowned; the entry leaves the table and the handle denotes nothing to resume.
function form_task_disowned
    set -g form_handle (mktemp)
    command rm -f $form_handle
    begin
        suspend >$form_handle
    end &
    set -l spec (job_spec)
    settle_file $form_handle
    settle_suspended
    or return 1
    set -l handle (cat $form_handle)
    disown %$spec
    set -l disowned $status
    jobs -q %$spec 2>/dev/null
    set -l gone $status
    resume $handle >/dev/null 2>&1
    set -l invalid $status
    test $disowned = 0 -a $gone = 1 -a $invalid = 1
end

# A command-form source resumed into a capture: the source's stdout crosses the record.
function form_command_capture
    set -l source (suspend 'sh -c "seq 10"')
    set -l counted (count (resume $source))
    test $counted = 10
end

# A stream-form source resumed into a shell consumer: the stream crosses the record and the count.
function form_stream_consumer
    set -l stream (seq 10 | suspend)
    set -l counted (resume $stream | count)
    test $counted = 10
end

# Return whether the shell has no job entry, no descriptor beyond the baseline, and no zombie child.
function settled
    set -l baseline $argv[1]
    jobs -q 2>/dev/null
    and return 1
    if test -d /proc/self/fd
        set -l fds (count /proc/self/fd/*)
        test $fds = $baseline
        or return 1
    end
    set -l children (command ps --ppid $fish_pid -o stat= 2>/dev/null)
    string match -q '*Z*' -- $children
    and return 1
    return 0
end

# Warm up the shell's own descriptor and child baseline, then record it.
form_task_resume
form_task_killed
form_task_child_killed
form_task_disowned
form_command_capture
form_stream_consumer
set -l baseline 0
if test -d /proc/self/fd
    set baseline (count /proc/self/fd/*)
end

set -l forms form_task_resume form_task_killed form_task_child_killed form_task_disowned form_command_capture form_stream_consumer
set -l effects_ok 0
set -l settled_ok 0
set -l iterations 0
set -l effects_resume 0
set -l effects_killed 0
set -l effects_child 0
set -l effects_disowned 0
set -l effects_capture 0
set -l effects_stream 0
for round in (seq 3)
    for offset in (seq 0 5)
        set -l rotated (math $offset + $round)
        set -l form $forms[(math $rotated % 6 + 1)]
        set iterations (math $iterations + 1)
        $form
        set -l form_ok $status
        test $form_ok = 0
        and set effects_ok (math $effects_ok + 1)
        switch $form
            case form_task_resume
                test $form_ok = 0; and set effects_resume (math $effects_resume + 1)
            case form_task_killed
                test $form_ok = 0; and set effects_killed (math $effects_killed + 1)
            case form_task_child_killed
                test $form_ok = 0; and set effects_child (math $effects_child + 1)
            case form_task_disowned
                test $form_ok = 0; and set effects_disowned (math $effects_disowned + 1)
            case form_command_capture
                test $form_ok = 0; and set effects_capture (math $effects_capture + 1)
            case form_stream_consumer
                test $form_ok = 0; and set effects_stream (math $effects_stream + 1)
        end
        settled $baseline
        and set settled_ok (math $settled_ok + 1)
    end
end
echo iterations=$iterations effects_ok=$effects_ok settled_ok=$settled_ok
echo form_effects=resume:$effects_resume killed:$effects_killed child:$effects_child disowned:$effects_disowned capture:$effects_capture stream:$effects_stream
# CHECK: iterations=18 effects_ok=18 settled_ok=18
# CHECK: form_effects=resume:3 killed:3 child:3 disowned:3 capture:3 stream:3
