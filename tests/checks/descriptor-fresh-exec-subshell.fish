# RUN: fish=%fish %fish %s

# An exec_subshell entry (argparse validation) starts with the shell's standard
# input, not with the enclosing block's input, and bubbles an explicit fd.
echo shell-stdin | $fish -c '
    function validate_input
        read -l line
        echo via-fd3=$line >&3
    end
    begin
        argparse "x=!validate_input" -- -x 5
    end < /dev/null 3>&1
'
# CHECK: via-fd3=shell-stdin

# Its standard error is the shell's, not the enclosing block's redirect.
function validate_stderr
    echo validation-err >&2
end
begin
    argparse 'x=!validate_stderr' -- -x 5
end 2>/dev/null
# CHECKERR: validation-err

# Its explicit descriptors come from the enclosing execution.
function validate_bubble
    echo via-bubble >&3
end
begin
    argparse 'x=!validate_bubble' -- -x 5
end 3>&1
# CHECK: via-bubble
