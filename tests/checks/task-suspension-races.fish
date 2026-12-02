# RUN: %fish %s

# Return the job spec of the most recently started job.
function race_job_spec
    set -l lines (builtin jobs)
    string replace -r '^([0-9]+)\t.*' '$1' -- $lines[1]
end

# Two tasks resume one handle: the record is affine, so exactly one consumes the continuation and
# the other reports the consumed suspension.
set -l handle_file (mktemp)
begin
    echo raced_start
    suspend > $handle_file
    echo raced_continued
end &
sleep 0.2
set -l raced_handle (cat $handle_file)
set -l first_out (mktemp)
set -l second_out (mktemp)
set -l first_status (mktemp)
set -l second_status (mktemp)
begin
    resume $raced_handle > $first_out 2>&1
    echo $status > $first_status
end &
begin
    resume $raced_handle > $second_out 2>&1
    echo $status > $second_status
end &
wait
set -l outcomes (cat $first_out $second_out)
echo continued_lines=(count (string match -a -r '^raced_continued$' -- $outcomes))
echo consumed_lines=(count (string match -a -r 'consumed' -- $outcomes))
echo statuses=(math (cat $first_status) + (cat $second_status))
# CHECK: raced_start
# CHECK: continued_lines=1
# CHECK: consumed_lines=1
# CHECK: statuses=1

# A job with a finished task stage and a stopped process stage reports the live-stage aggregate: the
# job is suspended when every live stage is stopped and at least one is.
begin
    true
end | command sleep 30 &
sleep 0.3
set -l mixed_spec (race_job_spec)
set -l mixed_targets (jobs -i %$mixed_spec)
kill -STOP $mixed_targets
sleep 0.2
set -l mixed_listing (builtin jobs)
string match -q '*suspended*' -- $mixed_listing
echo mixed_suspended=$status
wait $mixed_targets
echo mixed_wait=$status
kill -CONT $mixed_targets 2>/dev/null
kill -TERM $mixed_targets 2>/dev/null
wait $mixed_targets 2>/dev/null
# CHECK: mixed_suspended=0
# CHECK: mixed_wait=2

# A job with a suspended task stage and a running process stage is partially suspended and reports
# as running.
set -l partial_handle_file (mktemp)
begin
    suspend > $partial_handle_file
end | command sleep 30 &
sleep 0.3
set -l partial_spec (race_job_spec)
set -l partial_targets (jobs -i %$partial_spec)
set -l partial_listing (builtin jobs)
string match -q '*suspended*' -- $partial_listing
echo partial_suspended=$status
kill -TERM $partial_targets 2>/dev/null
wait $partial_targets 2>/dev/null
# CHECK: partial_suspended=1

# A task job that is only blocked, not suspended, is not reported as suspended; wait -n returns
# when the job finishes.
begin
    sleep 0.4
    echo blocked_done
end &
sleep 0.2
set -l blocked_listing (builtin jobs)
string match -q '*suspended*' -- $blocked_listing
echo blocked_suspended=$status
wait -n
echo wait_n=$status
# CHECK: blocked_suspended=1
# CHECK: blocked_done
# CHECK: wait_n=0

# Job spec recycling: each new task job's spec is the newest entry, the job is signalled through
# that spec, and waiting reports that job's status rather than a previous completion.
set -l reuse_ok 0
for i in (seq 5)
    begin
        sleep 30
    end &
    set -l spec (race_job_spec)
    set -l identity (jobs -i %$spec)
    kill -TERM $identity
    wait $identity
    set -l waited $status
    jobs -q
    set -l present $status
    test $waited = 143 -a $present = 1
    and set reuse_ok (math $reuse_ok + 1)
end
echo reuse_ok=$reuse_ok
# CHECK: reuse_ok=5
