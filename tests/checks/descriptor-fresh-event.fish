# RUN: fish=%fish %fish %s

# The event handler is a fresh execution: its standard input is the shell's, not
# the enclosing block's; its standard output and error are the shell's; and an
# explicit descriptor below those standards is visible.
echo event-stdin | $fish -c '
    function fresh_event --on-event fresh-probe
        read -l line
        echo event-stdin=$line
        echo event-out
        echo event-err >&2
        echo event-fd3 >&3
    end
    begin
        set -l got (begin
            emit fresh-probe
            echo sub-out
        end)
        echo got=$got
    end < /dev/null 3>&1
'
# CHECK: event-stdin=event-stdin
# CHECK: event-out
# CHECK: event-fd3
# CHECK: got=sub-out
# CHECKERR: event-err
