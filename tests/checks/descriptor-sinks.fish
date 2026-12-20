# RUN: %fish %s

# A closed destination is the discard sink for a builtin stage, wait emission and
# a resume endpoint: the operation still completes successfully and produces no
# bytes.
echo ledger 1>&-
echo builtin_status=$status

# The command form returns a handle for the waiting test: wait --emit targets
# that handle rather than relying on a process-name lookup and job discovery.
set -l wait_handle (suspend 'sleep 0.2')
wait --emit $wait_handle 1>&-
echo wait_emit_status=$status

set -l handle (suspend --fd 3 'sh -c "echo three >&3"')
resume $handle 3>&-
echo resume_status=$status

# CHECK: builtin_status=0
# CHECK: wait_emit_status=0
# CHECK: resume_status=0
