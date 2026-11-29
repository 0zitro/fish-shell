# RUN: %fish %s

set -l descriptor_file (mktemp)
echo inherited >$descriptor_file

# A block stage's redirection is the base a nested external process inherits.
begin
    /bin/sh -c 'cat <&3'
end 3<$descriptor_file
# CHECK: inherited

# A function stage's redirection reaches an external process in its own job.
function stage_reader
    /bin/sh -c 'cat <&3'
end
stage_reader 3<$descriptor_file | cat
# CHECK: inherited

# A background stage task keeps its redirection for a nested job.
begin
    /bin/sh -c 'cat <&3'
end 3<$descriptor_file &
wait
# CHECK: inherited

rm $descriptor_file
