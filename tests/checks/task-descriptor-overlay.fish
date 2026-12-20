# RUN: %fish %s

set -l directory (mktemp -d)

function overlay_coroutine --inherit-variable=directory
    begin
        echo outer-before
        begin
            echo inner-before
            set -l cap (suspend >&4)
            echo inner-fd6=$cap >&6
            echo inner-after=$cap
        end 6>$directory/inner
        echo outer-after
    end >$directory/trace
end

function overlay_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line marker
            echo driver_status=$status
        else
            echo got:$line
        end
    end
end

overlay_coroutine 4>&1 | overlay_driver
echo trace=(string join , -- (command cat $directory/trace))
echo inner=(string join , -- (command cat $directory/inner))

# CHECK: driver_status=0
# CHECK: trace=outer-before,inner-before,inner-after=marker,outer-after
# CHECK: inner=inner-fd6=marker

command rm -rf $directory
