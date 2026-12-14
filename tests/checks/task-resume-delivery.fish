# RUN: %fish %s

# A suspended handle is emitted on its own channel, so the values a resumption delivers need not end
# in a newline: each value keeps its explicit separation and its embedded newlines.
set -l body 'begin
    string collect -aN -- v1\n >&2
    suspend >&3
    string collect -aN -- v2\n\nv2 >&2
    suspend >&3
    string collect -aN -- v3\n\n
end'
set -l publication (suspend --fd 3:out $body)

# Each resumption delivers its values and the handle of the state it stops at: the values go to the
# command's standard error and the handle to the captured standard output, which the recorded channel
# 3 feeds.
set -l first_handle (resume $publication 3>&1 | command cat)
echo first_handle_count=(count $first_handle)
string match -qr '^\^[0-9]+$' -- $first_handle
echo first_handle_shape=$status
set -l second_handle (resume $first_handle 3>&1 | command cat)
echo second_handle_count=(count $second_handle)
string match -qr '^\^[0-9]+$' -- $second_handle
echo second_handle_shape=$status
# CHECK: first_handle_count=1
# CHECK: first_handle_shape=0
# CHECK: second_handle_count=1
# CHECK: second_handle_shape=0
# CHECKERR: v1
# CHECKERR: v2
# CHECKERR:
# CHECKERR: v2

# The last resumption returns to the task's own evaluation context, and the value it captures keeps
# its explicit separation: one element with its embedded newlines.
set -l values (resume $second_handle)
echo value_count=(count $values)
echo value=(string escape -- $values[1])
# CHECK: value_count=1
# CHECK: value=v3\n\n
