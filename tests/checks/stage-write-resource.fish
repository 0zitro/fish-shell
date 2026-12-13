# RUN: %fish %s
#REQUIRES: test -e /proc/self/status

# A stage's output is not held in the shell when its destination does not need the shell to write it
# later: the peak resident set does not grow with the bytes written. Linux states the peak in /proc.
function peak_kb
    string match -rg 'VmHWM:\s+(\d+)' < /proc/$fish_pid/status
end

# A device: the builtin writes each chunk through the descriptor as it produces it.
set -l before (peak_kb)
string repeat -n 32000000 x >/dev/null
set -l growth (math (peak_kb) - $before)
test $growth -lt 20000
echo device_bounded=$status
# CHECK: device_bounded=0

# A process-fed pipe of a foreground job: the same, and the write blocks only the producing task.
set -l before (peak_kb)
string repeat -n 32000000 x | command sleep 0.2
set -l growth (math (peak_kb) - $before)
test $growth -lt 20000
echo process_pipe_bounded=$status
# CHECK: process_pipe_bounded=0

# A pipe whose reader the shell evaluates: the bytes are kept for the stage's write operation, as one
# narrow copy, and not as the wide capture a materialised stage would hold.
set -l before (peak_kb)
string repeat -n 32000000 x | begin
    command cat >/dev/null
end
set -l growth (math (peak_kb) - $before)
test $growth -gt 16000
and test $growth -lt 80000
echo task_pipe_growth_in_range=$status
# CHECK: task_pipe_growth_in_range=0
