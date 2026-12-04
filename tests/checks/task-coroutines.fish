# RUN: fish=%fish %fish %s

# Wait until the file exists and has content.
function wait_file
    for attempt in (seq 200)
        test -s $argv[1]
        and return 0
        sleep 0.01
    end
    return 1
end

# A suspended generator receives the words its next `suspend` expands to: the capture around the
# suspension holds the delivered words, the handle goes to fd 3 for the driver, and the loop frame
# survives each point.
function loop_coroutine
    for n in 1 2 3
        set -l cap (suspend >&3)
        echo reply-$n=$cap
    end
end

# The driver resolves each handle with a numbered request and records the resume status beside the
# reply it follows.
function loop_driver
    set -l n 0
    set -l pending_status 0
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            set n (math $n + 1)
            resume $line get$n
            set pending_status $status
        else
            echo $line
            echo point_status_$n=$pending_status
        end
    end
end

loop_coroutine 3>&1 | loop_driver
echo remaining_job=(builtin jobs -q; echo $status)
# CHECK: reply-1=get1
# CHECK: point_status_1=0
# CHECK: reply-2=get2
# CHECK: point_status_2=0
# CHECK: reply-3=get3
# CHECK: point_status_3=0
# CHECK: remaining_job=1

# Two tasks ping-pong over the job's own pipe: the producer sends its suspension handle as it stops,
# the consumer reads the handle and resumes the producer from inside its segment, and the producer's
# output records the request it received.
function ping_producer
    for n in 1 2 3
        set -l cap (suspend >&3)
        echo request-$n=$cap[1]
    end
end

function ping_consumer
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            echo consumer_handle_ok
            resume $line request
            echo consumer_status=$status
        else
            echo producer:$line
        end
    end
end

ping_producer 3>&1 | ping_consumer
echo pingpong_pipeline=(string join , -- $pipestatus)
# CHECK: consumer_handle_ok
# CHECK: consumer_status=0
# CHECK: producer:request-1=request
# CHECK: consumer_handle_ok
# CHECK: consumer_status=0
# CHECK: producer:request-2=request
# CHECK: consumer_handle_ok
# CHECK: consumer_status=0
# CHECK: producer:request-3=request
# CHECK: pingpong_pipeline=0,0

# A suspension in a nested call keeps the call and loop frames: each yield resumes inside the called
# function, prints the received request, and returns to the loop for the next value.
function coroutine_emit -a n
    echo value-$n
    set -l cap (suspend >&3)
    echo yielded-$n=$cap
end
function coroutine_generator
    for n in 1 2 3
        coroutine_emit $n
    end
end

# The driver resumes the generator through each handle and reports the resume status.
function nested_driver
    set -l n 0
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            set n (math $n + 1)
            resume $line go$n
            echo nested_status_$n=$status
        else
            echo $line
        end
    end
end

coroutine_generator 3>&1 | nested_driver
echo generator_pipeline=(string join , -- $pipestatus)
# CHECK: value-1
# CHECK: nested_status_1=0
# CHECK: yielded-1=go1
# CHECK: value-2
# CHECK: nested_status_2=0
# CHECK: yielded-2=go2
# CHECK: value-3
# CHECK: nested_status_3=0
# CHECK: yielded-3=go3
# CHECK: generator_pipeline=0,0

# A suspension retains the task's store, current directories and function namespace, and keeps them
# out of the session; the handles travel to the driver through fd 3.
set -l directory (mktemp -d)
set -l original_cwd (pwd)
function session_function
    echo session_function
end

function store_coroutine -a directory
    cd $directory
    function task_function
        echo task_function
    end
    set captured task_captured
    set -l ack (suspend >&3)
    echo cwd_ok=(test (pwd) = $directory; echo $status)
    session_function
    task_function
    echo captured=$captured
    set ack (suspend >&3)
    echo second_cwd_ok=(test (pwd) = $directory; echo $status)
end

# The driver resumes each suspension and reports the resume status.
function store_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line go
            echo store_resume=$status
        else
            echo $line
        end
    end
end

store_coroutine $directory 3>&1 | store_driver
echo session_cwd_ok=(test (pwd) = $original_cwd; echo $status)
functions -q task_function
echo session_function_status=$status
functions -q session_function
echo session_function_present=$status
command rm -rf $directory
# CHECK: store_resume=0
# CHECK: cwd_ok=0
# CHECK: session_function
# CHECK: task_function
# CHECK: captured=task_captured
# CHECK: store_resume=0
# CHECK: second_cwd_ok=0
# CHECK: session_cwd_ok=0
# CHECK: session_function_status=1
# CHECK: session_function_present=0

# Two suspended tasks are resumed independently: each has its own store and its own file, resuming
# one does not advance the other, and each suspension point keeps its own handle.
set -l directory (mktemp -d)
begin
    suspend >$directory/first_handle
    echo first >$directory/first_file
end &
begin
    suspend >$directory/second_handle
    echo second >$directory/second_file
end &
wait_file $directory/first_handle
wait_file $directory/second_handle
set -l first_handle (command cat $directory/first_handle)
set -l second_handle (command cat $directory/second_handle)
resume $first_handle
echo first_status=$status
echo first_file=(command cat $directory/first_file)
echo second_not_yet=(test -e $directory/second_file; echo $status)
resume $second_handle
echo second_status=$status
echo second_file=(command cat $directory/second_file)
echo first_after=(command cat $directory/first_file)
command rm -rf $directory
# CHECK: first_status=0
# CHECK: first_file=first
# CHECK: second_not_yet=1
# CHECK: second_status=0
# CHECK: second_file=second
# CHECK: first_after=first

# A retrying task negotiates its policy with a driver over the job's own pipes: each suspension sends
# its handle through fd 3 into the driver's input, the driver reads the attempt and the handle and
# resumes with `retry` or `stop`, and the task's return is the pipeline stage's status.
function retry_coroutine
    for attempt in 1 2 3
        echo attempting:$attempt
        set -l cap (suspend >&3)
        echo policy:$cap[1]
        if test "$cap[1]" = stop
            echo stopped_at:$attempt
            return 7
        end
    end
    echo exhausted
    return 9
end

# The driver reads the coroutine's protocol and supplies the policy word for each attempt.
function retry_driver
    set -l attempt 0
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            if test $attempt = 2
                resume $line stop
            else
                resume $line retry
            end
            echo driver-resumed-$attempt=$status
            continue
        end
        set -l kind (string replace -r ':.*' '' -- $line)
        set -l value (string replace -r '^[^:]*:' '' -- $line)
        switch $kind
            case attempting
                set attempt $value
            case policy
                echo driver-observed-$attempt=$value
            case stopped_at
                echo driver-stopped=$value
        end
    end
end

retry_coroutine 3>&1 | retry_driver
echo retry_pipeline=(string join , -- $pipestatus)
# CHECK: driver-resumed-1=0
# CHECK: driver-observed-1=retry
# CHECK: driver-resumed-2=7
# CHECK: driver-observed-2=stop
# CHECK: driver-stopped=2
# CHECK: retry_pipeline=7,0

# A worker task consumes a request stream on its stdin and sends each acknowledgement request through
# fd 3: one pipe feeds the worker, one pipe carries its handles and results to the driver, and the
# resume words are the acknowledgements. The worker's loop, its input channel and its ack channel are
# the only state it holds.
function request_worker
    while read -l request
        set -l ack (suspend >&3)
        echo served:$request
    end
    echo drained
end

# The driver acknowledges each worker yield and relays the worker's results.
function ack_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line ack
            echo acked=$status
        else
            echo worker:$line
        end
    end
end

printf 'alpha\nbeta\n' | request_worker 3>&1 | ack_driver
echo worker_pipeline=(string join , -- $pipestatus)
# CHECK: acked=0
# CHECK: worker:served:alpha
# CHECK: acked=0
# CHECK: worker:served:beta
# CHECK: worker:drained
# CHECK: worker_pipeline=0,0,0
