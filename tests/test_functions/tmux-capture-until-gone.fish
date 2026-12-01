# Return once the tmux pane has not contained `pattern` for one interval.
function tmux-capture-until-gone
    for i in (seq 100)
        isolated-tmux capture-pane -p | string match -q -- $argv[1]
        or begin
            tmux-sleep
            isolated-tmux capture-pane -p | string match -q -- $argv[1]
            or return 0
        end
        tmux-sleep
    end
    return 1
end
