# RUN: fish=%fish %fish %s

# Return the job spec of the most recently started job.
function task_job_spec
    set -l lines (builtin jobs)
    string replace -r '^([0-9]+)\t.*' '$1' -- $lines[1]
end

# Wait until the job's first stage suspends.
function wait_task_suspended
    set -l spec $argv[1]
    for attempt in (seq 200)
        string match -q '*suspended*' -- (builtin jobs %$spec 2>/dev/null)
        and return 0
        sleep 0.01
    end
    return 1
end

# Return the identity of the job's first task stage.
function task_identity
    builtin jobs -i %$argv[1] | string match --regex '^\^[0-9]+$' | head -1
end

# The words a resume delivers are the suspended command's result: they are produced at that
# command's position on the enclosing evaluation's output, while the command's own redirection holds
# the handle.
set -l output_file (mktemp)
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    echo before
    suspend >$handle_file
    echo after
end >$output_file &
sleep 0.3
set -l handle (command cat $handle_file)
resume $handle one two 2>/dev/null
sleep 0.3
echo delivered=(string join , -- (command cat $output_file))
echo delivered_handle=(string join , -- (string replace -- "$handle" '' (command cat $handle_file)))
command rm -f $output_file $handle_file
# CHECK: delivered=before,one,two,after
# CHECK: delivered_handle=

# A capture destination keeps the result's explicit elements: an embedded newline and an empty word
# survive, and the redirected handle does not enter the capture.
set -l directory (mktemp -d)
begin
    set -l cap (suspend >$directory/control)
    printf 'count=%s\n' (count $cap) >$directory/out
    for word in $cap
        printf 'word:%s\n' (string escape -- $word) >>$directory/out
    end
end &
sleep 0.3
set -l handle (command cat $directory/control)
set -l embedded (printf 'first\nsecond' | string collect)
resume $handle "$embedded" '' trailing 2>/dev/null
sleep 0.3
command cat $directory/out
command rm -rf $directory
# CHECK: count=3
# CHECK: word:first\nsecond
# CHECK: word:''
# CHECK: word:trailing

# A descriptor destination serialises the result as records: one line per word, so an embedded
# newline becomes a line break and an empty word becomes an empty line.
set -l output_file (mktemp)
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    suspend >$handle_file
end >$output_file &
sleep 0.3
set -l handle (command cat $handle_file)
set -l embedded (printf 'first\nsecond' | string collect)
resume $handle "$embedded" '' trailing 2>/dev/null
sleep 0.3
command cat --show-all $output_file
command rm -f $output_file $handle_file
# CHECK: first$
# CHECK: second$
# CHECK: $
# CHECK: trailing$

# A resume with no values delivers an empty result: the stage's output gains nothing.
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    suspend >$handle_file
end &
sleep 0.3
set -l handle (command cat $handle_file)
resume $handle 2>/dev/null
sleep 0.3
echo empty=(count (command cat $handle_file))
command rm -f $handle_file
# CHECK: empty=1

# A suspended command that feeds a downstream stage delivers its result to that stage's pipe: the
# handle follows its own redirection and the consumer receives the resumed words.
set -l directory (mktemp -d)
begin
    suspend >$directory/control | command cat >$directory/out
end &
sleep 0.3
set -l handle (command cat $directory/control)
resume $handle piped-one piped-two 2>/dev/null
sleep 0.3
echo piped=(string join , -- (command cat $directory/out))
command rm -rf $directory
# CHECK: piped=piped-one,piped-two

# Without a redirection the handle is the command's output and the words are its result; both reach
# the capture, the handle first.
set -l directory (mktemp -d)
begin
    set -l cap (suspend)
    printf 'packed=%s\n' (string join , -- $cap) >$directory/out
end &
set -l spec (task_job_spec)
wait_task_suspended $spec
set -l identity (task_identity $spec)
resume $identity packed-one 2>/dev/null
sleep 0.2
command cat $directory/out
command rm -rf $directory
# CHECK: {{^packed=\^[0-9]+,packed-one$}}

# Values are rejected on a suspension that records only descriptors, and the record stays usable.
set -l stream_handle (printf x | suspend)
resume $stream_handle value 2>/dev/null
echo rejected=$status
set -l streamed (resume $stream_handle 2>/dev/null)
echo streamed=(count $streamed)
# CHECK: rejected=2
# CHECK: streamed=1

# Delivered values are data, not status: the suspension keeps the status it froze, and the values do
# not change it.
set -l output_file (mktemp)
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    false
    suspend >$handle_file
    echo frozen=$status
end >$output_file &
sleep 0.3
set -l handle (command cat $handle_file)
resume $handle value 2>/dev/null
echo resume_status=$status
sleep 0.3
echo delivered_output=(string join , -- (command cat $output_file))
command rm -f $output_file $handle_file
# CHECK: resume_status=0
# CHECK: delivered_output=value,frozen=1
