# RUN: fish=%fish %fish %s

# The words a resume delivers are the resumed `suspend`'s output: they are produced at the suspended
# command's position, before the resumed segment's later output.
set -l output_file (mktemp)
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    echo before
    suspend >$handle_file
    echo after
end >$output_file &
sleep 0.3
set -l handle (cat $handle_file)
resume $handle one two 2>/dev/null
sleep 0.3
echo delivered=(string join , -- (command cat $output_file))
echo delivered_handle=(string join , -- (string replace -- "$handle" '' (command cat $handle_file)))
command rm -f $output_file $handle_file
# CHECK: delivered=before,after
# CHECK: delivered_handle=,one,two

# A delivered word keeps its bytes, including embedded newlines; the file sink separates the words by
# newline.
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    suspend >$handle_file
end &
sleep 0.3
set -l handle (cat $handle_file)
set -l word (string join \n embedded line)
resume $handle $word trailing 2>/dev/null
sleep 0.3
echo bytes:
command cat --show-all $handle_file
command rm -f $handle_file
# CHECK: bytes:
# CHECK: {{^\^[0-9]+\$}}
# CHECK: {{^embedded\$}}
# CHECK: {{^line\$}}
# CHECK: {{^trailing\$}}

# A resume with no values delivers an empty expansion: the stage's output gains nothing.
set -l handle_file (mktemp)
command rm -f $handle_file
begin
    suspend >$handle_file
end &
sleep 0.3
set -l handle (cat $handle_file)
resume $handle 2>/dev/null
sleep 0.3
echo empty=(count (command cat $handle_file))
command rm -f $handle_file
# CHECK: empty=1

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
set -l handle (cat $handle_file)
resume $handle value 2>/dev/null
echo resume_status=$status
sleep 0.3
echo frozen_status=(string match -r 'frozen=[0-9]+' -- (command cat $output_file))
command rm -f $output_file $handle_file
# CHECK: resume_status=0
# CHECK: frozen_status=frozen=1
