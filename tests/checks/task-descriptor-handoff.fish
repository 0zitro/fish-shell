# RUN: %fish %s

# A recorded stream above descriptor 2 that the resuming command routes to its standard output feeds
# the job's in-place consumer directly: the producer writes into the recorded descriptor, so the
# resuming task never holds the stream.
set -l h (suspend --fd 3 'sh -c "seq 100000 >&3"')
set -l n (resume $h 3>&1 | count)
echo handoff_count=$n
# CHECK: handoff_count=100000

# Two recorded outputs that feed the same pipeline edge keep the relay: the edge carries both
# streams, and one hand-off can give the consumer only one descriptor.
set -l h (suspend --fd 3 'sh -c "echo a; echo b >&3"')
set -l got (resume $h 3>&1 | begin; read -l first; read -l second; echo $first,$second; end | string join ,)
echo both=$got
# CHECK: both=a,b

# A consumer stage that is a task, not the pipeline's last in-place stage, reads the relayed stream
# while the resuming task moves it.
set -l h (suspend --fd 3 'sh -c "seq 4 >&3"')
set -l got (resume $h 3>&1 | begin; read -l line; echo got=$line; end | count)
echo task_consumer=$got
# CHECK: task_consumer=1

# The in-place consumer closes the recorded descriptor when it finishes: the producer's next write
# fails and the resuming stage returns the producing job's point status instead of waiting for a
# reader.
set -l h (suspend --fd 3 'sh -c "seq 100000 >&3"')
resume $h 3>&1 | begin
    read -l line
    echo first=$line
end
echo resume_status=$pipestatus[1]
# CHECK: first=1
# CHECK: resume_status=0

# A consumer that redirects its standard input reads the redirection, not the pipeline edge, so the
# recorded stream is relayed into the pipeline and the consumer is unaffected.
set -l file (mktemp)
echo fileline > $file
set -l h (suspend --fd 3 'sh -c "echo streamed >&3"')
set -l got (resume $h 3>&1 | begin; read -l line < $file; echo got=$line; end | string join ,)
echo redirect=$got
# CHECK: redirect=got=fileline

# Independent suspensions hand their streams to independent consumers.
set -l first (suspend --fd 3 'sh -c "echo one >&3"')
set -l second (suspend --fd 3 'sh -c "echo two >&3"')
set -l a (resume $first 3>&1 | begin; read -l line; echo $line; end | string join ,)
set -l b (resume $second 3>&1 | begin; read -l line; echo $line; end | string join ,)
echo pair=a$a,b$b
# CHECK: pair=aone,btwo

# A consumer reads a delivery to its end: the resuming command owns the end of what it delivers, so a
# producer that suspends when the delivery ends does not hold the consumer open. The delivery carries
# the producer's next handle as its last line, on the descriptor path and on the task path alike.
set -l delivery (resume (suspend 'begin; echo v1; suspend; echo v2; suspend; echo v3; end') | string collect)
set -l delivery_lines (string split \n -- $delivery)
echo delivery_line_count=(count $delivery_lines)
string match -qr '^v1\n\^[0-9]+$' -- $delivery
echo delivery_shape=$status
set -l second (resume $delivery_lines[2] | string collect)
set -l second_lines (string split \n -- $second)
echo second_line_count=(count $second_lines)
string match -qr '^v2\n\^[0-9]+$' -- $second
echo second_shape=$status
echo answer=(resume $second_lines[2] | string collect)
# CHECK: delivery_line_count=2
# CHECK: delivery_shape=0
# CHECK: second_line_count=2
# CHECK: second_shape=0
# CHECK: answer=v3
