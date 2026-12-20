# RUN: fish=%fish %fish %s

set -g directory (mktemp -d)
echo 'read -l line
echo autoload-stdin=$line
echo autoload-out
echo autoload-err >&2
echo autoload-fd3 >&3
function autoload_probe
    echo function-out
    echo function-fd3 >&3
end' > $directory/autoload_probe.fish

# The autoloaded source is a fresh execution over the current stack: its standard
# input is the shell's, its standards are the shell's, and fd 3 bubbles to it.
echo autoload-stdin | $fish -c '
    set -l directory $argv[1]
    set -g fish_function_path $directory $fish_function_path
    function fresh_autoload
        set -l got (begin
            autoload_probe
            echo sub-out
        end)
        echo got=(string join , -- $got)
    end
    begin
        fresh_autoload
    end < /dev/null 3>&1
' $directory
# CHECK: autoload-stdin=autoload-stdin
# CHECK: autoload-out
# CHECK: autoload-fd3
# CHECK: function-fd3
# CHECK: got=function-out,sub-out
# CHECKERR: autoload-err

command rm -rf $directory
