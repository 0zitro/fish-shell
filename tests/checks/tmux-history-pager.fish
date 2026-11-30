# RUN: %fish %s
# REQUIRES: command -v tmux
# REQUIRES: test -z "$CI"

# The default history-delete binding is shift-delete which
# won't work on terminals that don't support CSI u, so rebind.
isolated-tmux-start -C '
    set -g fish_autosuggestion_enabled 0
    bind alt-d history-delete or backward-delete-char
'

# Set up history
for i in (seq 50 -1 1)
    isolated-tmux send-keys "true $i$(if test $(math $i % 2) = 1; echo !; end)" Enter
end

# Return once the pager's pane contains every given line, and still contains them after one more
# interval.  The captures below are taken after this, so they reflect the state the keys produced
# rather than an intermediate redraw, and keys still queued behind the expected frame have been
# processed before the next keys are sent.
function capture-until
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

# Return once the pane has not contained `pattern` for one interval.
function capture-until-gone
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

isolated-tmux send-keys C-l
isolated-tmux send-keys C-r
isolated-tmux send-keys C-s
capture-until 'prompt 50> true 1!' 'Items 1 to 12 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 1!
# CHECK: search:
# CHECK: ► true 1!  ► true 3!  ► true 5!  ► true 7!  ► true 9!  ► true 11!
# CHECK: ► true 2   ► true 4   ► true 6   ► true 8   ► true 10  ► true 12
# CHECK: Items 1 to 12 of 50

isolated-tmux send-keys C-r
capture-until 'prompt 50> true 13!' 'Items 13 to 24 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 13!
# CHECK: search:
# CHECK: ► true 13!  ► true 15!  ► true 17!  ► true 19!  ► true 21!  ► true 23!
# CHECK: ► true 14   ► true 16   ► true 18   ► true 20   ► true 22   ► true 24
# CHECK: Items 13 to 24 of 50

isolated-tmux send-keys C-s
isolated-tmux send-keys C-s
capture-until 'prompt 50> true 1!' 'Items 1 to 12 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 1!
# CHECK: search:
# CHECK: ► true 1!  ► true 3!  ► true 5!  ► true 7!  ► true 9!  ► true 11!
# CHECK: ► true 2   ► true 4   ► true 6   ► true 8   ► true 10  ► true 12
# CHECK: Items 1 to 12 of 50

isolated-tmux send-keys C-r
isolated-tmux send-keys C-r
capture-until 'prompt 50> true 25!' 'Items 25 to 36 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 25!
# CHECK: search:
# CHECK: ► true 25!  ► true 27!  ► true 29!  ► true 31!  ► true 33!  ► true 35!
# CHECK: ► true 26   ► true 28   ► true 30   ► true 32   ► true 34   ► true 36
# CHECK: Items 25 to 36 of 50

isolated-tmux send-keys C-s
capture-until 'prompt 50> true 13!' 'Items 13 to 24 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 13!
# CHECK: search:
# CHECK: ► true 13!  ► true 15!  ► true 17!  ► true 19!  ► true 21!  ► true 23!
# CHECK: ► true 14   ► true 16   ► true 18   ► true 20   ► true 22   ► true 24
# CHECK: Items 13 to 24 of 50

isolated-tmux send-keys !
isolated-tmux send-keys C-s
capture-until 'prompt 50> true 1!' 'search: !' 'Items 1 to 24 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 1!
# CHECK: search: !
# CHECK: ► true 1!  ► true 5!  ► true 9!   ► true 13!  ► true 17!  ► true 21!
# CHECK: ► true 3!  ► true 7!  ► true 11!  ► true 15!  ► true 19!  ► true 23!
# CHECK: Items 1 to 24 of 50

isolated-tmux send-keys C-r
capture-until 'prompt 50> true 25!' 'search: !' 'Items 25 to 48 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 25!
# CHECK: search: !
# CHECK: ► true 25!  ► true 29!  ► true 33!  ► true 37!  ► true 41!  ► true 45!
# CHECK: ► true 27!  ► true 31!  ► true 35!  ► true 39!  ► true 43!  ► true 47!
# CHECK: Items 25 to 48 of 50

isolated-tmux send-keys C-r
isolated-tmux send-keys C-r
capture-until 'prompt 50> true 49!' 'search: !' 'Items 49 to 50 of 50'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 49!
# CHECK: search: !
# CHECK: ► true 49!
# CHECK: Items 49 to 50 of 50

isolated-tmux send-keys M-d
isolated-tmux send-keys C-r
capture-until 'prompt 50> true 47!' 'search: !' 'Items 25 to 49 of 49'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 47!
# CHECK: search: !
# CHECK: ► true 25!  ► true 29!  ► true 33!  ► true 37!  ► true 41!  ► true 45!
# CHECK: ► true 27!  ► true 31!  ► true 35!  ► true 39!  ► true 43!  ► true 47!
# CHECK: Items 25 to 49 of 49

isolated-tmux send-keys C-s
isolated-tmux send-keys C-r
isolated-tmux send-keys M-d
capture-until 'prompt 50> true 27!' 'search: !' 'Items 26 to 48 of 48'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 27!
# CHECK: search: !
# CHECK: ► true 27!  ► true 31!  ► true 35!  ► true 39!  ► true 43!  ► true 47!
# CHECK: ► true 29!  ► true 33!  ► true 37!  ► true 41!  ► true 45!
# CHECK: Items 26 to 48 of 48

for i in (seq 11)
    isolated-tmux send-keys M-d
end
isolated-tmux send-keys Up
isolated-tmux send-keys M-d
capture-until 'prompt 50> true 23!' 'search: !'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 23!
# CHECK: search: !
# CHECK: ► true 1!  ► true 5!  ► true 9!   ► true 13!  ► true 17!  ► true 23!
# CHECK: ► true 3!  ► true 7!  ► true 11!  ► true 15!  ► true 19!

isolated-tmux send-keys !
capture-until 'search: !!' '(no matches)'
isolated-tmux capture-pane -p
# CHECK: prompt 50>
# CHECK: search: !!
# CHECK: (no matches)

isolated-tmux send-keys C-u
isolated-tmux send-keys M-d
capture-until 'prompt 50> true 2' 'Items 1 to 12 of 35'
isolated-tmux capture-pane -p
# CHECK: prompt 50> true 2
# CHECK: search:
# CHECK: ► true 2   ► true 4   ► true 6   ► true 8   ► true 10   ► true 12
# CHECK: ► true 3!  ► true 5!  ► true 7!  ► true 9!  ► true 11!  ► true 13!
# CHECK: Items 1 to 12 of 35

isolated-tmux send-keys -
isolated-tmux send-keys Escape
capture-until-gone 'search:'
isolated-tmux capture-pane -p
# CHECK: prompt 50>
