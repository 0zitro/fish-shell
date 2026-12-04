# RUN: fish=%fish %fish %s
#REQUIRES: test -d /proc/self/fd
#REQUIRES: command -v readlink

# Descriptor motifs: a pipeline distributes and re-opens its stages' descriptors, and a task keeps
# an explicit descriptor and its stream across a suspension.

# Wait until the shell's descriptor set is back to `expected`. A job's descriptor cleanup is observed
# at a command boundary; the retry re-reads the table across that boundary without a timer.
function wait_fd_count -a expected
    for attempt in (seq 200)
        set -l current (command ls /proc/$fish_pid/fd | count)
        test $current = $expected
        and return 0
    end
    return 1
end

# The fd-2 pipe is installed before the stage runs, so `/dev/stderr` re-opens it: `tee` copies its
# input into the sink through that descriptor while its stdout stays undecorated.
set -l copied (printf 'DATA\n' | command cat -- - 1>| command tee /dev/stderr 2>| command sed 's/^/sink:/')
echo copied=(string join , -- $copied)
# CHECK: copied=DATA,sink:DATA

# The same distribution with a shell-function sink: the function runs as a task stage whose fd 2 is
# the pipe, and its stdin receives the copied bytes.
function fancy_sink
    while read -l line
        set --append --global fancy_sink_lines $line
    end
end
printf 'PAYLOAD\n' | command cat -- - 1>| command tee /dev/stderr 2>| fancy_sink
echo function_sink=(string join , -- $fancy_sink_lines)
# CHECK: PAYLOAD
# CHECK: function_sink=PAYLOAD

# A stage-level descriptor swap drops an external's streams through the pipeline in swapped order.
command sh -c 'echo outer; echo inner >&2' 3>&1 1>&2 2>&3
# CHECK: inner
# CHECKERR: outer

# The same swap on a shell-function stage: the in-process descriptor table applies it too.
function swapping_stage
    echo function_out
    echo function_err >&2
end
swapping_stage 3>&1 1>&2 2>&3
# CHECK: function_err
# CHECKERR: function_out

# An explicit high descriptor is piped to a later stage and re-opened by name inside the source.
command sh -c 'echo one; printf "two\n" >/dev/fd/7' 7>| command sed 's/^/seven:/'
# CHECK: one
# CHECK: seven:two

# A shell-function sink re-opens its own stdin descriptor: the duplicate names the same description,
# so the first copy consumes the stream and the second open starts at its end.
function reopening_sink
    command cat /dev/fd/0
    command cat /dev/fd/0
    echo reopened_end
end
printf 'alpha\nbeta\n' | reopening_sink
# CHECK: alpha
# CHECK: beta
# CHECK: reopened_end

# A task's explicit descriptor keeps its identity across a suspension: the pipe it names before the
# suspension is the pipe it names after it, and a write through descriptor 7 reaches the driver. The
# identity reads the shell's own table through `$fish_pid`; `readlink` is an external process, so
# `/proc/self/fd` would name its table, not the shell's, and only works while the descriptor happens
# to be inherited.
function descriptor_coroutine
    set -l before (readlink /proc/$fish_pid/fd/7)
    set -l ack (suspend >&3)
    set -l after (readlink /proc/$fish_pid/fd/7)
    echo identity_same=(test "$before" = "$after"; echo $status)
    command sh -c 'printf "through-seven\n" >&7'
end

function descriptor_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line go
        else
            echo descriptor:$line
        end
    end
end

descriptor_coroutine 3>&1 7>&1 | descriptor_driver
echo descriptor_pipeline=(string join , -- $pipestatus)
# CHECK: descriptor:identity_same=0
# CHECK: descriptor:through-seven
# CHECK: descriptor_pipeline=0,0

# A pipeline sink suspends after its first read: the pipe holds the remaining bytes across the
# suspension, and the resumed sink receives them in order.
function suspending_sink
    read -l first
    echo sink-first=$first
    set -l ack (suspend >&3)
    while read -l line
        echo sink-rest=$line
    end
end

function sink_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line go
            echo sink_resumed=$status
        else
            echo sink:$line
        end
    end
end

printf 'one\ntwo\nthree\n' | suspending_sink 3>&1 | sink_driver
echo sink_pipeline=(string join , -- $pipestatus)
# CHECK: sink:sink-first=one
# CHECK: sink_resumed=0
# CHECK: sink:sink-rest=two
# CHECK: sink:sink-rest=three
# CHECK: sink_pipeline=0,0,0

# The same distribution names the pipe `/dev/fd/2` instead of `/dev/stderr`; the copy still reaches
# the sink and the stdout stream stays undecorated.
set -l copied (printf 'DATA\n' | command cat -- - 1>| command tee /dev/fd/2 2>| command sed 's/^/fd2:/')
echo fd2_copy=(string join , -- $copied)
# CHECK: fd2_copy=DATA,fd2:DATA

# A middle stage distributes its two streams: its stderr goes to the later stage, its stdout to the
# job's output, and the later stage receives only the stderr bytes.
function stderr_sink
    while read -l line
        echo sink:$line
    end
end
printf 'IN\n' | command cat 1>| command sh -c 'cat; echo MIDERR >&2' 2>| stderr_sink
echo mid_stdout_done
# CHECK: IN
# CHECK: sink:MIDERR
# CHECK: mid_stdout_done

# Repeated fancy pipelines return the shell's descriptor set to its baseline: the fd-2 pipes, the
# re-opened descriptors and the jobs' own fds leave nothing behind. The table read is the shell's
# own, so the count reads `/proc/$fish_pid/fd`, not `/proc/self/fd` of an external `ls`.
set -l baseline (command ls /proc/$fish_pid/fd | count)
for iteration in (seq 20)
    set -l ignored (printf 'x\n' | command cat -- - 1>| command tee /dev/stderr 2>| command cat)
end
wait_fd_count $baseline
echo pipeline_fds_held=$status
# CHECK: pipeline_fds_held=0

# Repeated suspensions over an explicit pipe descriptor likewise leave the descriptor set at its
# baseline after each job completes.
function suspension_coroutine
    set -l ack (suspend >&3)
end

function suspension_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line go
        end
    end
end

set -l baseline (command ls /proc/$fish_pid/fd | count)
for iteration in (seq 10)
    suspension_coroutine 3>&1 7>&1 | suspension_driver
end
wait_fd_count $baseline
echo suspension_fds_held=$status
# CHECK: suspension_fds_held=0
