# RUN: fish=%fish %fish %s

set -g directory (mktemp -d)

# The child shell has its own fd 5 open to a known file. Inside the command
# substitution, an explicit capture binding at fd 5 sits over a lower file; a
# background job must strip both standard and explicit captures to the shell's
# own descriptors rather than retain the capture or reveal the lower file.
$fish -c '
    set -l directory $argv[1]
    set -l out (begin
        begin
            begin
                echo background-out
                echo background-fd5 >&5
            end &
        end 5>&1
        wait
        echo sub-out
    end 5>$directory/lower)
    # Quoting makes the empty substitution one empty word; unquoted, an empty
    # substitution is a zero-element Cartesian factor, so the whole word disappears.
    echo "out=$(string join , -- $out)"
    echo "lower=$(string join , -- (command cat $directory/lower))"
' $directory 5>$directory/known
echo "known=$(string join , -- (command cat $directory/known))"

# CHECK: background-out
# CHECK: out=sub-out
# CHECK: lower=
# CHECK: known=background-fd5

command rm -rf $directory
