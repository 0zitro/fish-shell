# RUN: fish=%fish %fish %s

# The command form's source is one evaluation: every statement writes the recorded descriptors and
# runs in the source task's store.
set -l handle (suspend --fd 5:out 'echo first >&5; echo second >&5')
echo handle_count=(count $handle)
resume $handle 5>| command sed 's/^/line:/'
echo resume_status=$status
# CHECK: handle_count=1
# CHECK: line:first
# CHECK: line:second
# CHECK: resume_status=0

# The operands are joined with spaces, exactly as the operands of `eval` are.
set -l handle (suspend --fd 5:out 'echo' 'joined' '>&5')
echo joined_count=(count $handle)
resume $handle 5>| command sed 's/^/joined:/'
# CHECK: joined_count=1
# CHECK: joined:joined

set -l word expanded
set -l handle (suspend --fd 5:out echo $word '>&5' ';' echo 'second' '>&5')
resume $handle 5>| command sed 's/^/words:/'
# CHECK: words:expanded
# CHECK: words:second

set -l handle (suspend 'echo one; set -g source_global 1')
resume $handle
echo one_status=$status
echo session_global=(set -q source_global; echo $status)
# CHECK: one
# CHECK: one_status=0
# CHECK: session_global=1

# A `suspend` in any statement is a task suspension of the source, and the shell continues.
set -l handle (suspend --fd 3:out 'echo before; suspend >&3; echo after')
echo outer_count=(count $handle)
echo shell_continues
wait $handle
echo point_status=$status
string match -q '*suspended*' -- (builtin jobs)
echo source_suspended=$status
disown $handle 2>/dev/null
set -l disown_status $status
set -l detached_pid $last_pid
wait $detached_pid
set -l detached_status $status
echo disown_status=$disown_status
echo detached_status=$detached_status
# CHECK: outer_count=1
# CHECK: shell_continues
# CHECK: point_status=0
# CHECK: source_suspended=0
# CHECK: disown_status=0
# CHECK: detached_status=0

# A resumed source state writes through the resuming command's descriptors: the inner suspension's
# handle leaves through the resumer's explicit descriptor 4, which is an alias to the resumer's
# captured standard output; the words reach the suspended command's capture, and the statements after
# it write to the resumer's streams.
set -g directory (mktemp -d)
function source_state
    set -l words (suspend >&4)
    echo words=(string join , -- $words) >>$directory/state
    echo after_stdout
    echo after_stderr >&2
end
set -l outer (suspend --fd 4:out 'source_state')
set -l lines (resume $outer 4>&1)
set -l inner (string match -r '\^[0-9]+' -- $lines)[-1]
resume $inner -- a b c >$directory/out 2>$directory/err
echo state=(command cat $directory/state)
echo out=(string join , -- (command cat $directory/out))
echo err=(command cat $directory/err)
command rm -rf $directory
# CHECK: state=words=a,b,c
# CHECK: out=after_stdout
# CHECK: err=after_stderr
