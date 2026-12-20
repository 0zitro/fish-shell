# RUN: fish=%fish %fish %s

# A command substitution starts with the shell's standard input, not with the
# enclosing block's input, while its output is its own capture.
begin
    echo one
    echo two
end | $fish -c '
    begin
        set -l read_line (read -l line; echo $line)
        echo read=$read_line
        set -l cat_line (command cat)
        echo cat=(string join , -- $cat_line)
    end < /dev/null
'
# CHECK: read=one
# CHECK: cat=two

# Standard error is the shell's, not the enclosing block's redirect.
begin
    set -l got (echo sub-err >&2; echo sub-out)
    echo got=$got
end 2>/dev/null
# CHECK: got=sub-out
# CHECKERR: sub-err

# An explicit descriptor below the standard layer is visible in the substitution.
begin
    set -l got (echo sub-fd3 >&3; echo sub-captured)
    echo got=$got
end 3>&1
# CHECK: sub-fd3
# CHECK: got=sub-captured
