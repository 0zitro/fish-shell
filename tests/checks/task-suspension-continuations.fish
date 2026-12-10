# RUN: %fish %s

# Suspension is transparent to the evaluation state: the frame that suspends keeps exactly the
# state the syntax denotes, and resuming continues from that point. The metamorphic relation states
# this without naming the machinery: each program runs twice, once with its suspension marker's
# suspension skipped and once executed and driven, and the two traces and final statuses are equal.
#
# Equality alone would be vacuous if both runs did nothing, so each case also states the exact trace
# the construct denotes and the number of suspension points the program reaches. A run that drops a
# frame's work, repeats it, or stops at a point it does not reach fails both the expected trace and
# the point count. The marker is a command in the same frames, not a nested evaluation, because a
# task cannot suspend inside a native evaluation.

# The suspension marker: settled by the case flag so the two executions differ only here.
function mark_suspension
    if test "$case_drive" = 1
        suspend >$case_handle
    end
end

# Run `case_function` with the marker settled by `drive`, resume every point it reaches, and record
# its trace, its final job status, and the number of points driven.
function run_body
    set -g case_drive $argv[2]
    set -g case_output $argv[3]
    set -g case_handle $argv[4]
    command rm -f $case_handle
    begin
        $argv[1]
    end &
    set -l spec (task_job_spec)
    set -l points 0
    set -l status_of_job 0
    while true
        builtin jobs -q %$spec 2>/dev/null
        or break
        set -l identity (jobs -i %$spec)
        wait $identity 2>/dev/null
        set status_of_job $status
        if not builtin jobs -q %$spec 2>/dev/null
            break
        end
        # A suspended job has written its handle; drive that point and reach the next one.
        set -l attempts 0
        while not test -s $case_handle
            set attempts (math $attempts + 1)
            test $attempts -gt 100
            and break
            sleep 0.01
        end
        resume (cat $case_handle) >/dev/null
        set status_of_job $status
        set points (math $points + 1)
        builtin jobs -q %$spec 2>/dev/null
        or break
    end
    echo $status_of_job >$argv[6]
    echo $points >$argv[5]
end

# Compare the two executions of `case_function` and state the expected trace and point count.
function run_case
    set -l name $argv[1]
    set -l case_function $argv[2]
    set -l expected_points $argv[3]
    set -l expected_trace $argv[4]
    set -l plain_trace (mktemp)
    set -l driven_trace (mktemp)
    set -l plain_status_file (mktemp)
    set -l driven_status_file (mktemp)
    set -l plain_points_file (mktemp)
    set -l driven_points_file (mktemp)
    run_body $case_function 0 $plain_trace (mktemp) $plain_points_file $plain_status_file
    set -l handle_file (mktemp)
    run_body $case_function 1 $driven_trace $handle_file $driven_points_file $driven_status_file
    set -l plain_trace_value (string join '|' -- (cat $plain_trace))
    set -l driven_trace_value (string join '|' -- (cat $driven_trace))
    set -l plain_points (cat $plain_points_file)
    set -l driven_points (cat $driven_points_file)
    set -l trace_equal 0
    if test "$plain_trace_value" = "$driven_trace_value"
        set trace_equal 1
    end
    set -l expected_equal 0
    if test "$driven_trace_value" = "$expected_trace"
        set expected_equal 1
    end
    set -l points_equal 0
    if test $plain_points = 0 -a $driven_points = $expected_points
        set points_equal 1
    end
    echo case=$name trace=$driven_trace_value trace_equal=$trace_equal expected_equal=$expected_equal points=(cat $plain_points_file)/(cat $driven_points_file) points_equal=$points_equal statuses=(cat $plain_status_file)/(cat $driven_status_file)
end

# A block: the suspending frame and the block's continuation are retained.
function case_block
    printf 'start\n' >>$case_output
    mark_suspension
    printf 'end\n' >>$case_output
end

# An `if`: the branch's continuation is retained.
function case_if
    if test -n x
        printf 'then\n' >>$case_output
        mark_suspension
        printf 'then-end\n' >>$case_output
    end
end

# A `for`: the loop continues at the element after the suspension, so both elements run once.
function case_for
    for value in a b
        printf 'loop=%s\n' $value >>$case_output
        mark_suspension
    end
    printf 'tail\n' >>$case_output
end

# A `while`: the counter binding survives the suspension, so the loop runs twice and not more.
function case_while
    set -l count 0
    while test $count -lt 2
        set count (math $count + 1)
        printf 'count=%s\n' $count >>$case_output
        mark_suspension
    end
end

# A `switch`: the matched case's continuation is retained.
function case_switch
    switch b
        case b
            printf 'case\n' >>$case_output
            mark_suspension
            printf 'case-end\n' >>$case_output
    end
end

# A function called twice: each call reaches its own point, and both calls complete.
function case_function
    function case_function_fragment
        printf 'fn\n' >>$case_output
        mark_suspension
        printf 'fn-end\n' >>$case_output
    end
    case_function_fragment
    case_function_fragment
end

# Nested blocks: the enclosing block's continuation survives the inner suspension.
function case_nested_block
    begin
        printf 'outer\n' >>$case_output
        begin
            printf 'inner\n' >>$case_output
            mark_suspension
            printf 'inner-end\n' >>$case_output
        end
        printf 'outer-end\n' >>$case_output
    end
end

# A block inside a loop: the suspension resumes inside the iteration that reached it, and the loop
# then runs its next iteration.
function case_nested_loop
    for value in a b
        begin
            printf 'block=%s\n' $value >>$case_output
            mark_suspension
            printf 'block-end=%s\n' $value >>$case_output
        end
    end
end

# The final status of the evaluation survives the suspension: the resumed segment exits with 7.
function case_final_status
    printf 'before\n' >>$case_output
    mark_suspension
    printf 'exit-end\n' >>$case_output
    exit 7
end

run_case block case_block 1 'start|end'
run_case if case_if 1 'then|then-end'
run_case for case_for 2 'loop=a|loop=b|tail'
run_case while case_while 2 'count=1|count=2'
run_case switch case_switch 1 'case|case-end'
run_case function case_function 2 'fn|fn-end|fn|fn-end'
run_case nested_block case_nested_block 1 'outer|inner|inner-end|outer-end'
run_case nested_loop case_nested_loop 2 'block=a|block-end=a|block=b|block-end=b'
run_case final_status case_final_status 1 'before|exit-end'

# CHECK: case=block trace=start|end trace_equal=1 expected_equal=1 points=0/1 points_equal=1 statuses=0/0
# CHECK: case=if trace=then|then-end trace_equal=1 expected_equal=1 points=0/1 points_equal=1 statuses=0/0
# CHECK: case=for trace=loop=a|loop=b|tail trace_equal=1 expected_equal=1 points=0/2 points_equal=1 statuses=0/0
# CHECK: case=while trace=count=1|count=2 trace_equal=1 expected_equal=1 points=0/2 points_equal=1 statuses=0/0
# CHECK: case=switch trace=case|case-end trace_equal=1 expected_equal=1 points=0/1 points_equal=1 statuses=0/0
# CHECK: case=function trace=fn|fn-end|fn|fn-end trace_equal=1 expected_equal=1 points=0/2 points_equal=1 statuses=0/0
# CHECK: case=nested_block trace=outer|inner|inner-end|outer-end trace_equal=1 expected_equal=1 points=0/1 points_equal=1 statuses=0/0
# CHECK: case=nested_loop trace=block=a|block-end=a|block=b|block-end=b trace_equal=1 expected_equal=1 points=0/2 points_equal=1 statuses=0/0
# CHECK: case=final_status trace=before|exit-end trace_equal=1 expected_equal=1 points=0/1 points_equal=1 statuses=7/7
