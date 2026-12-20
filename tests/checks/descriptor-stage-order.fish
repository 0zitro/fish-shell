# RUN: %fish %s

set -l directory (mktemp -d)

# The job's output pipe is established before the stage's command redirection, so
# the explicit redirect overrides it and the downstream stage sees end of file.
echo redirected 1>$directory/file | command cat >$directory/pipe
# Quoting makes the empty substitution one empty word; unquoted, an empty
# substitution is a zero-element Cartesian factor, so the whole word disappears.
echo "file=$(string join , -- (command cat $directory/file))"
echo "pipe=$(string join , -- (command cat $directory/pipe))"
# CHECK: file=redirected
# CHECK: pipe=

# An alias recorded in the command redirections still names the job's output pipe.
set -l seen (command sh -c 'echo via-three >&3' 3>&1 1>$directory/other | command cat)
echo "seen=$seen"
echo "other=$(string join , -- (command cat $directory/other))"
# CHECK: seen=via-three
# CHECK: other=

# The job's input pipe is established after the stage's command redirection, so
# the pipe supplies the stage's standard input.
echo from-pipe | command cat 0</dev/null
# CHECK: from-pipe

command rm -rf $directory
