# Return once a line of the tmux pane matches the regular expression, and still matches after one
# more interval; the settle discards an intermediate redraw.
function tmux-capture-until-line
    for i in (seq 100)
        string match -qr -- $argv[1] (isolated-tmux capture-pane -p)
        or begin
            tmux-sleep
            continue
        end
        tmux-sleep
        string match -qr -- $argv[1] (isolated-tmux capture-pane -p)
        and return 0
    end
    echo CAPTURE-UNTIL-FAILED: $argv[1]
    isolated-tmux capture-pane -p | string escape
    return 1
end
