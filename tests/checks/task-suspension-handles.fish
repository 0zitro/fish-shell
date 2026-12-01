# RUN: fish=%fish %fish %s

# Return the job spec of the most recently started job.
function task_job_spec
    set -l lines (builtin jobs)
    string replace -r '^([0-9]+)\t.*' '$1' -- $lines[1]
end

set -g handle_file (mktemp)
status job-control full

# The userland %N expansion passes a suspension handle through; only the builtin resolves it.
set -l expanded_handle (__fish_expand_pid_args '^7')
echo expanded_handle=$expanded_handle
# CHECK: expanded_handle=^7

# wait observes a task suspension's point without consuming it: the handle is the event's identity
# and the status is the point's status, not the waiting task's.
begin
    false
    suspend > $handle_file
    echo waited_second
end &
sleep 0.3
set -l wait_handle (cat $handle_file)
string match -qr '^\^[0-9]+$' -- $wait_handle
echo wait_handle_shape=$status
builtin wait --emit $wait_handle
echo wait_point=$status
jobs -q
echo wait_jobs=$status
resume $wait_handle >/dev/null
echo wait_resume=$status
# CHECK: wait_handle_shape=0
# CHECK: {{^\^[0-9]+$}}
# CHECK: 1
# CHECK: wait_point=1
# CHECK: wait_jobs=0
# CHECK: wait_resume=0

# bg and fg accept a suspension handle and have the job-level meaning of the spec.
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
wait %$bg_job
echo bg_wait=$status
begin
    echo fg_first
    suspend > $handle_file
    echo fg_second
end &
sleep 0.3
set -l fg_handle (cat $handle_file)
fg $fg_handle 2>/dev/null
echo fg_status=$status
jobs -q
echo fg_gone=$status
# CHECK: bg_first
# CHECK: bg_status=0
# CHECK: bg_second
# CHECK: bg_wait=0
# CHECK: fg_first
# CHECK: {{.*}}fg_second
# CHECK: fg_status=0
# CHECK: fg_gone=1

# kill accepts a suspension handle and signals the job's evaluation closure.
begin
    echo kill_first
    suspend > $handle_file
    echo kill_second
end &
sleep 0.3
set -l kill_job (task_job_spec)
set -l kill_handle (cat $handle_file)
kill -TERM $kill_handle
echo kill_status=$status
builtin wait %$kill_job
echo kill_wait=$status
# CHECK: kill_first
# CHECK: kill_status=0
# CHECK: kill_wait=143

# disown accepts a task suspension handle: the entry is removed and the handle denotes no
# suspension afterwards.
begin
    echo disown_first
    suspend > $handle_file
    echo disown_second
end &
sleep 0.3
set -l disown_handle (cat $handle_file)
disown $disown_handle
echo disown_status=$status
jobs -q
echo disown_jobs=$status
resume $disown_handle 2>/dev/null
echo disown_resume=$status
# CHECK: disown_first
# CHECK: disown_status=0
# CHECK: disown_jobs=1
# CHECK: disown_resume=1

# A stream suspension keeps its job link; disown closes its recorded descriptors and removes the
# entry, so the producer sees a closed consumer and the handle denotes no suspension.
set -l stream_handle (seq 100000 | suspend)
jobs -q
echo stream_listed=$status
disown $stream_handle
echo stream_disown=$status
jobs -q
echo stream_gone=$status
resume $stream_handle 2>/dev/null
echo stream_resume=$status
# CHECK: stream_listed=0
# CHECK: stream_disown=0
# CHECK: stream_gone=1
# CHECK: stream_resume=1

# wait observes a stream suspension's producing job without consuming the suspension; the recorded
# bytes remain for a later resume.
set -l waited_stream (printf abc | suspend)
builtin wait --emit $waited_stream
echo stream_wait=$status
set -l stream_bytes (resume $waited_stream)
echo stream_bytes=$stream_bytes
# CHECK: {{^\^[0-9]+$}}
# CHECK: 0
# CHECK: stream_wait=0
# CHECK: stream_bytes=abc

# disown closes the recorded stream; the producer observes a closed consumer.
set -l closed_marker (mktemp)
command rm -f $closed_marker
set -l closed_stream (begin
    command sh -c 'trap "" PIPE; sleep 0.2; echo x; echo closed > '$closed_marker 2>/dev/null
end | suspend)
disown $closed_stream
sleep 0.5
test -e $closed_marker
echo stream_consumer_closed=$status
command rm -f $closed_marker
# CHECK: stream_consumer_closed=0

# A suspension whose producing job is gone still resolves: the event reports 0, a process-directed
# verb fails for lack of a target, and disown removes the record.
set -l finished_handle (begin; echo finished; end | suspend)
sleep 0.2
kill $finished_handle 2>/dev/null
echo no_live_kill=$status
builtin wait --emit $finished_handle
echo no_live_wait=$status
disown $finished_handle
echo no_live_disown=$status
# CHECK: no_live_kill=1
# CHECK: {{^\^[0-9]+$}}
# CHECK: 0
# CHECK: no_live_wait=0
# CHECK: no_live_disown=0

# A consumed handle reports the consumed state, distinct from a handle that denotes no suspension,
# whichever job-control verb reads it.
begin
    suspend > $handle_file
    echo consumed_second
end &
sleep 0.3
set -l consumed_handle (cat $handle_file)
resume $consumed_handle >/dev/null 2>&1
bg $consumed_handle 2>/dev/null
echo consumed_bg=$status
fg $consumed_handle 2>/dev/null
echo consumed_fg=$status
kill $consumed_handle 2>/dev/null
echo consumed_kill=$status
builtin wait $consumed_handle 2>/dev/null
echo consumed_wait=$status
disown $consumed_handle 2>/dev/null
echo consumed_disown=$status
for verb in fg kill wait bg disown
    set -l consumed_message
    set -l unknown_message
    switch $verb
        case fg
            set consumed_message (fg $consumed_handle 2>&1 >/dev/null)
            set unknown_message (fg '^999999' 2>&1 >/dev/null)
        case kill
            set consumed_message (kill $consumed_handle 2>&1 >/dev/null)
            set unknown_message (kill '^999999' 2>&1 >/dev/null)
        case wait
            set consumed_message (builtin wait $consumed_handle 2>&1 >/dev/null)
            set unknown_message (builtin wait '^999999' 2>&1 >/dev/null)
        case bg
            set consumed_message (bg $consumed_handle 2>&1 >/dev/null)
            set unknown_message (bg '^999999' 2>&1 >/dev/null)
        case disown
            set consumed_message (disown $consumed_handle 2>&1 >/dev/null)
            set unknown_message (disown '^999999' 2>&1 >/dev/null)
    end
    string match -q -- $consumed_message $unknown_message
    echo consumed_{$verb}_distinct=$status
    string length -q -- $consumed_message
    echo consumed_{$verb}_reported=$status
end
# CHECK: consumed_bg=1
# CHECK: consumed_fg=2
# CHECK: consumed_kill=1
# CHECK: consumed_wait=1
# CHECK: consumed_disown=1
# CHECK: consumed_fg_distinct=1
# CHECK: consumed_fg_reported=0
# CHECK: consumed_kill_distinct=1
# CHECK: consumed_kill_reported=0
# CHECK: consumed_wait_distinct=1
# CHECK: consumed_wait_reported=0
# CHECK: consumed_bg_distinct=1
# CHECK: consumed_bg_reported=0
# CHECK: consumed_disown_distinct=1
# CHECK: consumed_disown_reported=0

# `suspend SOURCE` publishes a command-form record and runs the source as a detached task; wait
# observes the source's first point and reports the source's status there.
set -l source_handle (suspend 'begin; false; suspend; echo source_after; end')
string match -qr '^\^[0-9]+$' -- $source_handle
echo source_handle_shape=$status
builtin wait --emit $source_handle
echo source_point=$status
disown $source_handle
echo source_disown=$status
# CHECK: source_handle_shape=0
# CHECK: {{^\^[0-9]+$}}
# CHECK: 1
# CHECK: source_point=1
# CHECK: source_disown=0

# wait -n --emit over two suspension handles writes one identity/status pair and returns; the
# emitted suspension is the one that resumes, and the other stays suspended and waitable.
function suspended_one
    begin
        suspend > $handle_file
        echo one
    end &
end
function suspended_two
    begin
        suspend > $handle_file
        echo two
    end &
end
suspended_one
sleep 0.3
set -l race_one (cat $handle_file)
suspended_two
sleep 0.3
set -l race_two (cat $handle_file)
set -l race_output (builtin wait -n --emit $race_one $race_two)
echo race_status=$status
set -l race_lines (string split \n -- $race_output)
echo race_line_count=(count $race_lines)
string match -qr '^\^[0-9]+$' -- $race_lines[1]
echo race_identity=$status
string match -qr '^[0-9]+$' -- $race_lines[2]
echo race_status_line=$status
set -l race_emitted $race_lines[1]
test $race_emitted = $race_one
set -l race_is_one $status
test $race_emitted = $race_two
set -l race_is_two $status
echo race_emitted_operand=(math $race_is_one + $race_is_two)
set -l race_other
if test $race_emitted = $race_one
    set race_other $race_two
else
    set race_other $race_one
end
resume $race_emitted >/dev/null 2>&1
echo race_resume_emitted=$status
builtin wait --emit $race_other >/dev/null
echo race_other_wait=$status
resume $race_other >/dev/null 2>&1
echo race_resume_other=$status
command rm -f $handle_file
# CHECK: race_status=0
# CHECK: race_line_count=2
# CHECK: race_identity=0
# CHECK: race_status_line=0
# CHECK: race_emitted_operand=1
# CHECK: race_resume_emitted=0
# CHECK: race_other_wait=0
# CHECK: race_resume_other=0
