# RUN: %fish %s

# A descriptor-only suspension whose producer is a task moves its stream through the consumer while
# the producer produces, whatever the stream's size. The block stage makes the producing job a task
# job, so the stream crosses the pipe capacity in the operation rather than in a user-space buffer.
set -l h (begin; seq 100000; end | suspend)
set -l n (resume $h | count)
echo count=$n
# CHECK: count=100000

# The same stream into a file destination.
set -l file (mktemp)
set -l h (begin; seq 100000; end | suspend)
resume $h > $file
echo status=$status
count < $file
# CHECK: status=0
# CHECK: 100000

# The same stream into a process consumer, which the job starts before the stream is produced.
set -l h (begin; seq 100000; end | suspend)
set -l n (resume $h | /usr/bin/wc -l)
echo wc=(string trim -- $n)
# CHECK: wc=100000

# A stream into a task consumer stage that is not the pipeline's last stage.
set -l h (begin; seq 3; end | suspend)
set -l consumer (resume $h | begin; read -l line; echo got=$line; end | string join ,)
echo consumer=$consumer
# CHECK: consumer=got=1

# A consumer that closes the pipeline early leaves the producer to observe the closed pipe and the
# job to complete; the resumed stage's status is the producing job's point status.
set -l h (seq 100000 | suspend)
resume $h | head -n 1
echo resume_status=$pipestatus[1]
# CHECK: 1
# CHECK: resume_status=0

# A command-form suspension records its standard input, and the resuming command moves a stream
# larger than the pipe capacity into the suspended reader.
set -l input (mktemp)
seq 100000 > $input
set -l h (suspend 'sh -c "cat"')
set -l out (mktemp)
resume $h < $input > $out
echo status=$status
count < $out
# CHECK: status=0
# CHECK: 100000

# A command-form suspension whose recorded input receives a closed standard input sees end of file.
set -l h (suspend 'sh -c "cat"')
resume $h < /dev/null
echo closed_stdin_status=$status
# CHECK: closed_stdin_status=0

# A command form recording descriptors 1 and 2 keeps each stream's byte order when the resuming
# command merges them; the cross-stream interleaving is unspecified.
set -l h (suspend 'sh -c "echo out1; echo err1 >&2; echo out2; echo err2 >&2"')
set -l out (mktemp)
set -l err (mktemp)
resume $h > $out 2> $err
echo out=(string join , (cat $out))
echo err=(string join , (cat $err))
# CHECK: out=out1,out2
# CHECK: err=err1,err2

# A recorded descriptor above 2 reaches the destination the resuming command names.
set -l h (suspend --fd 3 'sh -c "echo three >&3"')
set -l file (mktemp)
resume $h 3> $file
echo fd3=(cat $file)
# CHECK: fd3=three

# A recorded descriptor above 2 that the resuming command routes to its standard output feeds the
# shell consumer through the hand-off, so the stream is not relayed through the resuming task.
set -l h (suspend --fd 3 'sh -c "seq 100000 >&3"')
set -l n (resume $h 3>&1 | count)
echo handoff_count=$n
# CHECK: handoff_count=100000

# The resuming command's own standard output catch: a suspension whose recorded output is its
# standard error reaches the command's standard error.
set -l h (suspend 'sh -c "echo e >&2"')
set -l err (mktemp)
resume $h 2> $err
echo stderr=(cat $err)
# CHECK: stderr=e
