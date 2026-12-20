# RUN: %fish %s

# A constructed task receives the recorded endpoint as its own inherited descriptor, so the source
# evaluation's peer is consumed by the task rather than by a relay in the shell. The explicit
# inout declaration names the side the reader uses, which is the dual of the recorded side.
set -l pair (suspend --fd 3=socketpair 'sh -c "echo one >&3"')
set -l reader (suspend --fd 3:inout=recorded:$pair 'sh -c "cat <&3"')
resume $reader
# CHECK: one

# The command record keeps its other entries and its job link after one entry is moved, and the
# source task keeps its own suspension. Both tasks must therefore be resumable by their own task
# handles, and the reader's adopted descriptor must survive the reader's own suspension.
set -g result_file (mktemp)
set -l pair (suspend --fd 3=socketpair --fd 4:out 'begin; echo ready >&3; suspend >&4; echo done >&3; end')
set -l reader (suspend --fd 3=recorded:$pair --fd 4:out 'begin; read -l line <&3; suspend >&4; read -l line <&3; echo $line > $result_file; end')
set -l writer_task (resume $pair 4>&1)
set -l reader_task (resume $reader 4>&1)
echo task_handles=(count $writer_task),(count $reader_task)
# CHECK: task_handles=1,1
resume $writer_task
echo writer_status=$status
# CHECK: writer_status=0
resume $reader_task
echo reader_status=$status
# CHECK: reader_status=0
echo result=(cat $result_file)
# CHECK: result=done
command rm -f $result_file

# The record's endpoint is owned by the constructed task, not by either command record: the writer
# reaches EOF only when the reader task ends. The source command record is resumed as the
# completion gate, while the reader command record stays alive, so an extra owner in either record
# would keep the writer blocked.
set -g result_file (mktemp)
set -l pair (suspend --fd 3=socketpair 'sh -c "cat <&3 > $result_file"')
set -l reader (suspend --fd 4=recorded:$pair:3 'sh -c "echo hello >&4"')
resume $pair >/dev/null
echo closure_status=$status
# CHECK: closure_status=0
echo result=(cat $result_file)
# CHECK: result=hello
command rm -f $result_file

# A source descriptor is a key in the source evaluation's recorded map, not a target slot of the
# new task. A standard descriptor of the source evaluation is therefore usable as a source while
# the constructed task's own standard descriptors remain untouched.
set -l input (suspend 'sh -c "cat"')
set -l feeder (suspend --fd 3=recorded:$input:0 'sh -c "echo hello >&3"')
resume $input
# CHECK: hello
