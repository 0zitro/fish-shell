# RUN: fish=%fish %fish %s

# An assignment before a resume binds in the resumed task's store, and is exported to the segment's
# children; a name the store has no binding for goes into the innermost local scope.
set -l handle_file (mktemp)
command rm -f $handle_file
set -l use_site_local captured
begin
    suspend >$handle_file
    echo local=$use_site_local
    echo external=(command sh -c 'echo $use_site_local')
    echo fresh=$use_site_fresh
end &
sleep 0.3
set -l handle (cat $handle_file)
use_site_local=use_site use_site_fresh=fresh resume $handle
echo session_local=$use_site_local session_fresh=(set -q use_site_fresh; echo $status)
command rm -f $handle_file
# CHECK: local=use_site
# CHECK: external=use_site
# CHECK: fresh=fresh
# CHECK: session_local=captured session_fresh=1

# A captured binding the segment did not write returns to its captured value at the segment's end.
function use_site_two_segments -a handle_file
    set -l captured original
    begin
        suspend >$handle_file
        echo first=$captured
        suspend >$handle_file
        echo second=$captured
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_two_segments $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
captured=use_site resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
# CHECK: first=use_site
# CHECK: second=original

# A write by the segment to the same scope's binding remains after the assignment is dropped.
function use_site_written_segment -a handle_file
    set -l captured original
    begin
        suspend >$handle_file
        echo first=$captured
        set captured written
        suspend >$handle_file
        echo second=$captured
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_written_segment $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
captured=use_site resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
# CHECK: first=use_site
# CHECK: second=written

# A binding is installed in the global scope when that scope already contains it.
set -g use_site_global original
function use_site_global_segments -a handle_file
    begin
        suspend >$handle_file
        echo global_first=$use_site_global
        suspend >$handle_file
        echo global_second=$use_site_global
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_global_segments $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
use_site_global=use_site resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
set -e use_site_global
# CHECK: global_first=use_site
# CHECK: global_second=original

# A universal is shadowed in a local binding for the segment and is never written.
set -U use_site_universal universal
function use_site_universal_segments -a handle_file
    begin
        suspend >$handle_file
        echo universal_first=$use_site_universal
        suspend >$handle_file
        echo universal_second=$use_site_universal
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_universal_segments $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
use_site_universal=use_site resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
set -eU use_site_universal
# CHECK: universal_first=use_site
# CHECK: universal_second=universal

# A record without a continuation has no store, so the assignment belongs to the resume command only
# and the producer's environment is not changed.
set -g use_site_probe original
set -l stream_handle (printf x | suspend)
set -l streamed (use_site_probe=overlay resume $stream_handle)
echo producer=$use_site_probe streamed=(count $streamed)
set -e use_site_probe
# CHECK: producer=original streamed=1

# Several assignments share one resume: an existing name, a fresh name, a list from a command
# substitution, a quoted value with spaces, and a quoted value with an apostrophe.
function use_site_many -a handle_file
    set -l existing original
    begin
        suspend >$handle_file
        echo existing=$existing
        echo fresh=$fresh
        echo listed=(string join '|' -- $listed)
        echo spaced=(string join ',' -- $spaced)
        echo quoted=$quoted
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_many $handle_file
sleep 0.3
set -l handle (cat $handle_file)
existing=changed fresh=fresh_value listed=(printf 'one\ntwo\n') spaced='a b' quoted="apostrophe's" \
    resume $handle
command rm -f $handle_file
# CHECK: existing=changed
# CHECK: fresh=fresh_value
# CHECK: listed=one|two
# CHECK: spaced=a b
# CHECK: quoted=apostrophe's

# An empty assignment is a binding holding the empty string; removing the segment's binding leaves
# the name unset when the task store had no binding before.
function use_site_empty -a handle_file
    begin
        suspend >$handle_file
        echo empty_set=(set -q empty; echo $status) empty_count=(count $empty)
        suspend >$handle_file
        echo empty_after=(set -q empty; echo $status)
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_empty $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
empty= resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
# CHECK: empty_set=0 empty_count=1
# CHECK: empty_after=1

# An exported binding the segment did not write is restored with its export attribute: a child in
# the next segment reads the captured value from the environment.
set -gx use_site_exported exported_original
function use_site_exported_segments -a handle_file
    begin
        suspend >$handle_file
        echo exported_first=(command sh -c 'echo $use_site_exported')
        suspend >$handle_file
        echo exported_second=(command sh -c 'echo $use_site_exported')
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_exported_segments $handle_file
sleep 0.3
set -l first_handle (cat $handle_file)
use_site_exported=exported_use_site resume $first_handle
set -l second_handle (cat $handle_file)
resume $second_handle
sleep 0.2
command rm -f $handle_file
set -e use_site_exported
# CHECK: exported_first=exported_use_site
# CHECK: exported_second=exported_original

# The assignment belongs to the stage that runs `resume`, not to the job's first stage: it binds
# when `resume` is a later stage of a pipeline.
function use_site_pipeline -a handle_file
    begin
        suspend >$handle_file
        echo piped=$use_site_piped
    end &
end
set -l handle_file (mktemp)
command rm -f $handle_file
use_site_pipeline $handle_file
sleep 0.3
set -l handle (cat $handle_file)
set -l piped (printf pre | use_site_piped=pipeline resume $handle)
echo piped_result=$piped
command rm -f $handle_file
# CHECK: piped_result=piped=pipeline
