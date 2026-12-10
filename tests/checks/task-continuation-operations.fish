#RUN: %fish %s

set -l dir (mktemp -d)

# `resume --eval` runs only the source at the cursor; the stored continuation is not advanced.
set -l trace $dir/trace-eval
set -l handle_file $dir/handle-eval
begin
    echo before >>$trace
    suspend >$handle_file
    echo after >>$trace
end &
wait_file $handle_file
set -l handle (cat $handle_file)
resume --eval $handle -- "echo source >>$trace"
echo eval_status=$status
string match -q '*after*' -- (cat $trace)
echo continuation_untouched=$status
resume $handle
echo eval_resume_status=$status
echo eval_trace=(string join , -- (cat $trace))
# CHECK: eval_status=0
# CHECK: continuation_untouched=1
# CHECK: eval_resume_status=0
# CHECK: eval_trace=before,source,after

# A source that suspends consumes the peeked continuation and composes the new one.
set -l trace_suspend $dir/trace-suspend
set -l first_handle_file $dir/handle-first
set -l second_handle_file $dir/handle-second
begin
    echo before >>$trace_suspend
    suspend >$first_handle_file
    echo original >>$trace_suspend
end &
wait_file $first_handle_file
set -l first_handle (cat $first_handle_file)
resume --eval $first_handle -- "echo injected >>$trace_suspend; suspend >$second_handle_file; echo source_after >>$trace_suspend"
echo eval_suspend_status=$status
set -l second_handle (cat $second_handle_file)
echo eval_same_handle=(test "$first_handle" = "$second_handle"; echo $status)
resume $second_handle
echo eval_suspend_resume_status=$status
echo eval_suspend_trace=(string join , -- (cat $trace_suspend))
# CHECK: eval_suspend_status=0
# CHECK: eval_same_handle=1
# CHECK: eval_suspend_resume_status=0
# CHECK: eval_suspend_trace=before,injected,source_after,original

# Consecutive `--eval` commands insert one-shot code at successive cursors.
set -g trace_loop $dir/trace-loop
set -g loop_handle_file $dir/handle-loop
function cursor_loop
    for n in 1 2
        echo loop$n >>$trace_loop
        suspend >$loop_handle_file
    end
end
cursor_loop &
wait_file $loop_handle_file
set -l loop_handle (cat $loop_handle_file)
resume --eval $loop_handle -- "echo at1 >>$trace_loop"
resume $loop_handle
set -l next_loop_handle (cat $loop_handle_file)
echo loop_handle_stable=(test "$loop_handle" = "$next_loop_handle"; echo $status)
resume --eval $next_loop_handle -- "echo at2 >>$trace_loop"
resume $next_loop_handle
echo loop_status=$status
echo loop_trace=(string join , -- (cat $trace_loop))
# CHECK: loop_handle_stable=1
# CHECK: loop_status=0
# CHECK: loop_trace=loop1,at1,loop2,at2

# A descriptor-only suspension has no cursor to evaluate in.
set -l stream (begin
    echo streamed
end | suspend)
resume --eval $stream -- 'echo never' 2>/dev/null
echo stream_eval_status=$status
resume $stream | command cat
echo stream_resume_status=$status
# CHECK: stream_eval_status=2
# CHECK: streamed
# CHECK: stream_resume_status=0

# Two copies of one continuation share the store and run the operations after the copy point once
# each.
set -l trace_copy $dir/trace-copy
set -l copy_handle_file $dir/handle-copy
begin
    set -g counter 0
    suspend >$copy_handle_file
    set -g counter (math $counter + 1)
    echo mode=$mode counter=$counter >>$trace_copy
end &
wait_file $copy_handle_file
set -l copy_handle (cat $copy_handle_file)
set -l copied_handle (resume --copy $copy_handle)
string match -qr '^\^[0-9]+$' -- $copied_handle
echo copy_handle_shape=$status
mode=first resume $copy_handle
echo first_copy_status=$status
mode=second resume $copied_handle
echo second_copy_status=$status
echo copy_trace=(string join , -- (cat $trace_copy))
# CHECK: copy_handle_shape=0
# CHECK: first_copy_status=0
# CHECK: second_copy_status=0
# CHECK: copy_trace=mode=first counter=1,mode=second counter=2

# A copy carries the task-local evaluation data, including the frozen status.
set -l trace_status $dir/trace-status
set -l status_handle_file $dir/handle-status
begin
    command false
    suspend >$status_handle_file
    echo local_status=$status >>$trace_status
end &
wait_file $status_handle_file
set -l status_handle (cat $status_handle_file)
set -l copied_status_handle (resume --copy $status_handle)
resume $status_handle
resume $copied_status_handle
echo status_trace=(string join , -- (cat $trace_status))
# CHECK: status_trace=local_status=1,local_status=1

# `resume --eval` at the cursor of a command-form suspension.
set -l trace_command $dir/trace-command
set -l command_control $dir/control-command
set -l command_handle (suspend "begin; echo before >>$trace_command; suspend >$command_control; echo after >>$trace_command; end")
wait_file $command_control
set -l source_handle (cat $command_control)
echo command_handle_matches=(test "$command_handle" = "$source_handle"; echo $status)
resume --eval $source_handle -- "echo cursor >>$trace_command"
echo command_eval_status=$status
resume $source_handle
echo command_resume_status=$status
echo command_trace=(string join , -- (cat $trace_command))
# CHECK: command_handle_matches=1
# CHECK: command_eval_status=0
# CHECK: command_resume_status=0
# CHECK: command_trace=before,cursor,after

# A copy taken before `--eval` keeps the pre-evaluation continuation.
set -l trace_composed $dir/trace-composed
set -l composed_handle_file $dir/handle-composed
set -l composed_source_file $dir/handle-composed-source
begin
    echo pre >>$trace_composed
    suspend >$composed_handle_file
    echo post >>$trace_composed
end &
wait_file $composed_handle_file
set -l composed_handle (cat $composed_handle_file)
set -l preserved_handle (resume --copy $composed_handle)
resume --eval $composed_handle -- "echo cursor >>$trace_composed; suspend >$composed_source_file; echo source >>$trace_composed"
echo composed_eval_status=$status
set -l composed_new_handle (cat $composed_source_file)
echo composed_handle_stable=(test "$composed_handle" = "$composed_new_handle"; echo $status)
resume $preserved_handle
echo preserved_resume_status=$status
echo composed_after_copy=(string join , -- (cat $trace_composed))
resume $composed_new_handle
echo composed_resume_status=$status
echo composed_trace=(string join , -- (cat $trace_composed))
# CHECK: composed_eval_status=0
# CHECK: composed_handle_stable=1
# CHECK: preserved_resume_status=0
# CHECK: composed_after_copy=pre,cursor,post
# CHECK: composed_resume_status=0
# CHECK: composed_trace=pre,cursor,post,source,post

# A second task observes the retained continuation without consuming it.
set -l trace_observed $dir/trace-observed
set -l observed_handle_file $dir/handle-observed
begin
    echo observed_before >>$trace_observed
    suspend >$observed_handle_file
    echo observed_after >>$trace_observed
end &
wait_file $observed_handle_file
set -l observed_handle (cat $observed_handle_file)
resume --eval $observed_handle -- 'true'
wait $observed_handle
echo observed_point_status=$status
resume $observed_handle
echo observed_resume_status=$status
echo observed_trace=(string join , -- (cat $trace_observed))
# CHECK: observed_point_status=0
# CHECK: observed_resume_status=0
# CHECK: observed_trace=observed_before,observed_after

# A suspension inside a command substitution reached through argument expansion is retained by the
# calling task and resumed at the pending substitution.
set -l trace_command_substitution $dir/trace-command-substitution
set -l command_substitution_handle_file $dir/handle-command-substitution
begin
    set -l value (eval "echo substituted; suspend >$command_substitution_handle_file")
    echo "value=[$value]" >>$trace_command_substitution
end &
wait_file $command_substitution_handle_file
set -l command_substitution_handle (cat $command_substitution_handle_file)
resume $command_substitution_handle
echo command_substitution_resume_status=$status
echo command_substitution_trace=(string join , -- (cat $trace_command_substitution))
# CHECK: command_substitution_resume_status=0
# CHECK: command_substitution_trace=value=[substituted]

# A source that writes to the suspension's captured descriptor leaves those bytes for the resume
# that continues the evaluation, and several source words are joined and evaluated as in `eval`.
set -l trace_eval_capture $dir/trace-eval-capture
set -l eval_capture_handle_file $dir/handle-eval-capture
begin
    set -l value (begin
        echo captured_before
        suspend >$eval_capture_handle_file
        echo captured_after
    end)
    echo "value=[$(string join ' ' -- $value)]" >>$trace_eval_capture
end &
wait_file $eval_capture_handle_file
set -l eval_capture_handle (cat $eval_capture_handle_file)
resume --eval $eval_capture_handle -- echo injected
echo eval_capture_status=$status
resume $eval_capture_handle
echo eval_capture_resume_status=$status
echo eval_capture_trace=(string join , -- (cat $trace_eval_capture))
# CHECK: eval_capture_status=0
# CHECK: eval_capture_resume_status=0
# CHECK: eval_capture_trace=value=[captured_before injected captured_after]

# `--eval` and delivered values are mutually exclusive.
set -l trace_eval_mixed $dir/trace-eval-mixed
set -l eval_mixed_handle_file $dir/handle-eval-mixed
begin
    suspend >$eval_mixed_handle_file
    echo resumed >>$trace_eval_mixed
end &
wait_file $eval_mixed_handle_file
set -l eval_mixed_handle (cat $eval_mixed_handle_file)
resume $eval_mixed_handle value --eval 2>/dev/null
echo eval_mixed_status=$status
resume $eval_mixed_handle
echo eval_mixed_resume_status=$status
echo eval_mixed_trace=(string join , -- (cat $trace_eval_mixed))
# CHECK: eval_mixed_status=2
# CHECK: eval_mixed_resume_status=0
# CHECK: eval_mixed_trace=resumed

# A capture awaiting its child evaluation is a shared nested suspension: the first copy to resume
# finishes it, and the second observes it consumed without finishing it again.
set -l trace_substitution $dir/trace-substitution
set -l substitution_handle_file $dir/handle-substitution
begin
    set -l value (begin
        echo inner_before >>$trace_substitution
        suspend >$substitution_handle_file
        echo inner_after >>$trace_substitution
        echo inner_after
    end)
    echo "value=[$value]" >>$trace_substitution
end &
wait_file $substitution_handle_file
set -l substitution_handle (cat $substitution_handle_file)
set -l copied_substitution_handle (resume --copy $substitution_handle)
resume $substitution_handle
echo substitution_first_status=$status
resume $copied_substitution_handle
echo substitution_second_status=$status
echo substitution_trace=(string join , -- (cat $trace_substitution))
# CHECK: substitution_first_status=0
# CHECK: substitution_second_status=0
# CHECK: substitution_trace=inner_before,inner_after,value=[inner_after],inner_after,value=[]

# A recorded stream held by the continuation is affine across copies: the first consumer wins.
set -l trace_stream_affinity $dir/trace-stream-affinity
set -l stream_affinity_handle_file $dir/handle-stream-affinity
begin
    set -l inner (begin
        echo streamed
    end | suspend)
    suspend >$stream_affinity_handle_file
    resume $inner 2>/dev/null | command cat >>$trace_stream_affinity
    echo "stream_resume=$pipestatus[1]" >>$trace_stream_affinity
end &
wait_file $stream_affinity_handle_file
set -l stream_affinity_handle (cat $stream_affinity_handle_file)
set -l copied_stream_affinity_handle (resume --copy $stream_affinity_handle)
resume $stream_affinity_handle
echo stream_affinity_first_status=$status
resume $copied_stream_affinity_handle 2>/dev/null
echo stream_affinity_second_status=$status
set -l stream_affinity_lines (cat $trace_stream_affinity)
echo stream_affinity_first_inner=(string replace -r 'stream_resume=' '' -- $stream_affinity_lines[2])
echo stream_affinity_second_consumed=(test (string replace -r 'stream_resume=' '' -- $stream_affinity_lines[3]) -ne 0; echo $status)
echo stream_affinity_trace=(string join , -- $stream_affinity_lines)
# CHECK: stream_affinity_first_status=0
# CHECK: stream_affinity_second_status=0
# CHECK: stream_affinity_first_inner=0
# CHECK: stream_affinity_second_consumed=0
# CHECK: stream_affinity_trace=streamed,stream_resume=0,stream_resume=1

# A child process retained by the continuation is consumed by one copy's wait; the other observes it
# consumed.
set -l trace_child $dir/trace-child
set -l child_handle_file $dir/handle-child
begin
    command sleep 0.1 &
    set -l child $last_pid
    suspend >$child_handle_file
    wait $child 2>/dev/null
    echo child_wait=$status >>$trace_child
end &
wait_file $child_handle_file
set -l child_handle (cat $child_handle_file)
set -l copied_child_handle (resume --copy $child_handle)
resume $child_handle
echo child_first_status=$status
resume $copied_child_handle 2>/dev/null
echo child_second_status=$status
set -l child_trace_lines (cat $trace_child)
echo child_first_wait=(string replace -r 'child_wait=' '' -- $child_trace_lines[1])
echo child_second_consumed=(test (string replace -r 'child_wait=' '' -- $child_trace_lines[2]) -ne 0; echo $status)
# CHECK: child_first_status=0
# CHECK: child_second_status=0
# CHECK: child_first_wait=0
# CHECK: child_second_consumed=0

# Delivered words belong to the resumption, so copies deliver their own words independently.
set -l trace_delivery $dir/trace-delivery
set -l delivery_handle_file $dir/handle-delivery
begin
    set -l got (suspend >$delivery_handle_file)
    echo "got=[$got]" >>$trace_delivery
end &
wait_file $delivery_handle_file
set -l delivery_handle (cat $delivery_handle_file)
set -l copied_delivery_handle (resume --copy $delivery_handle)
resume $delivery_handle first
echo delivery_first_status=$status
resume $copied_delivery_handle second
echo delivery_second_status=$status
echo delivery_trace=(string join , -- (cat $trace_delivery))
# CHECK: delivery_first_status=0
# CHECK: delivery_second_status=0
# CHECK: delivery_trace=got=[first],got=[]

# `--copy` does not take delivered values and leaves the suspension available.
set -l trace_copy_values $dir/trace-copy-values
set -l copy_values_handle_file $dir/handle-copy-values
begin
    suspend >$copy_values_handle_file
    echo resumed >>$trace_copy_values
end &
wait_file $copy_values_handle_file
set -l copy_values_handle (cat $copy_values_handle_file)
resume --copy $copy_values_handle value 2>/dev/null
echo copy_values_status=$status
resume $copy_values_handle
echo copy_values_resume_status=$status
echo copy_values_trace=(string join , -- (cat $trace_copy_values))
# CHECK: copy_values_status=2
# CHECK: copy_values_resume_status=0
# CHECK: copy_values_trace=resumed

command rm -rf $dir
