# RUN: %fish %s

# A background block runs to completion and wait joins it.
begin
    sleep 0.01
    echo background
end &
wait
echo waited=$status
# CHECK: background
# CHECK: waited=0

# wait joins a background process and observes its output before returning.
/bin/sh -c 'sleep 0.01; echo child' &
set -l child_pid $last_pid
wait $child_pid
echo child_waited=$status
# CHECK: child
# CHECK: child_waited=0

# A suspended stream records a job; resume writes the stream to its output.
set -l handle (printf 'stream\n' | suspend)
set -l resumed (resume $handle)
echo resumed=$resumed
# CHECK: resumed=stream

# The command form starts the operands as a background pipeline before
# writing its handle.
set -l command_handle (suspend 'echo command-form')
set -l command_out (resume $command_handle)
echo command_out=$command_out
# CHECK: command_out=command-form
