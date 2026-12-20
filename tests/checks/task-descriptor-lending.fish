# RUN: %fish %s

set -g directory (mktemp -d)
set -l out (mktemp)
set -l fd3 (mktemp)

function lend_inner
    set -l cap (suspend >&4)
    read -l from_stdin
    echo stdin=$from_stdin
    echo after-stdout=$cap
    echo after-fd3=$cap >&3
    echo inner-fd6=$cap >&6
    echo inner-fd7=$cap >&7
    set -l nested (begin
        echo nested-fd3=$cap >&3
        echo nested-out
    end)
    echo nested=$nested
end

function lend_producer
    begin
        begin
            lend_inner 7>$directory/layer7
            echo block6-fd6 >&6
            echo block6-stdout
        end 6>$directory/layer6
        echo block5-fd5 >&5
        echo block5-stdout
    end 5>$directory/layer5
end

function lend_saver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            echo $line >$directory/handle
            return
        end
    end
end

# The producer suspends below several overlays. Its saved handle leaves through
# the job's pipe; the saver records it and returns, leaving the task suspended
# across a job-group boundary. The job listing reports the suspended state only
# after the saver has finished writing the handle.
echo task-input | lend_producer 4>&1 | lend_saver &
wait_suspended
set -l handle (command cat $directory/handle)

# The separate resumption lends the resumer's stdout and explicit fd 3. The
# overlays remain, standard input stays the task's, and a fresh substitution
# keeps its own stdout while seeing the lent explicit descriptor.
resume $handle marker >$out 3>$fd3
echo out=(string join , -- (command cat $out))
echo fd3=(string join , -- (command cat $fd3))
echo layer5=(string join , -- (command cat $directory/layer5))
echo layer6=(string join , -- (command cat $directory/layer6))
echo layer7=(string join , -- (command cat $directory/layer7))

# CHECK: out=stdin=task-input,after-stdout=marker,nested=nested-out,block6-stdout,block5-stdout
# CHECK: fd3=after-fd3=marker,nested-fd3=marker
# CHECK: layer5=block5-fd5
# CHECK: layer6=inner-fd6=marker,block6-fd6
# CHECK: layer7=inner-fd7=marker

command rm -rf $directory $out $fd3
