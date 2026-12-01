# Return once the tmux pane contains every given pattern, and still contains them after one more
# interval. A capture taken after this reflects the state the keys produced rather than an
# intermediate redraw, and keys still queued behind the expected frame have been processed.
function tmux-capture-until
    for i in (seq 100)
        set -l pane (isolated-tmux capture-pane -p)
        set -l matched 1
        for pattern in $argv
            string match -q -- $pattern $pane
            or set matched 0
        end
        if test $matched = 1
            tmux-sleep
            set -l settled (isolated-tmux capture-pane -p)
            set -l still_matched 1
            for pattern in $argv
                string match -q -- $pattern $settled
                or set still_matched 0
            end
            test $still_matched = 1
            and return 0
        end
        tmux-sleep
    end
    echo CAPTURE-UNTIL-FAILED: $argv
    isolated-tmux capture-pane -p | string escape
    return 1
end
