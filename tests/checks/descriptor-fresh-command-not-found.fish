# RUN: fish=%fish %fish %s

set -l directory (mktemp -d)
set -l out (mktemp)
set -l err (mktemp)
# The handler is a fresh execution: it reads the child shell's stdin, writes its
# ordinary output to stderr, and sees the block's explicit fd 3.
echo cnf-stdin | $fish -c '
    function fish_command_not_found
        read -l line
        echo cnf-stdin=$line
        echo cnf-out
        echo cnf-err >&2
        echo cnf-fd3 >&3
    end
    begin
        # A command substitution is cancelled by the failed command\'s error before
        # its capture can be read; piping into read keeps the fd-3 edge observable.
        begin; nonexistent-command-for-cnf; end 3>&1 | read -Ll got
        echo got=$got
    end < /dev/null
' >$out 2>$err

echo out=(string join , -- (command cat $out))
echo cnf_stdin_in_err=(string match -q -- cnf-stdin=cnf-stdin (command cat $err); echo $status)
echo cnf_out_in_err=(string match -q -- cnf-out (command cat $err); echo $status)
echo cnf_err_in_err=(string match -q -- cnf-err (command cat $err); echo $status)
echo cnf_fd3_in_err=(string match -q -- cnf-fd3 (command cat $err); echo $status)
echo cnf_stdin_in_out=(string match -q -- cnf-stdin (command cat $out); echo $status)

# CHECK: out=got=cnf-fd3
# CHECK: cnf_stdin_in_err=0
# CHECK: cnf_out_in_err=0
# CHECK: cnf_err_in_err=0
# CHECK: cnf_fd3_in_err=1
# CHECK: cnf_stdin_in_out=1

command rm -rf $directory $out $err
