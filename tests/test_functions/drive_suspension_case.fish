# Drive a suspension case that runs in a background task.
#
# The case function runs as the task; the driver resumes every suspension point it reaches and
# records the trace the function wrote to `$case_out`, the number of points it drove, and the task's
# final status. It returns 0 when the function reached `expected_points` points (the behaviour the
# case states) and 1 otherwise. It prints the observation as one line, so a caller's `# CHECK:`
# line states the expected behaviour and the case text can be moved between check files unchanged.
function drive_suspension_case -a name case_function expected_points
    set -g case_out (mktemp)
    set -g case_handle (mktemp)
    command rm -f $case_handle
    begin
        $case_function
    end &
    set -l specs (builtin jobs | string replace -r '^([0-9]+)\t.*' '$1')
    set -l spec $specs[1]
    set -l points 0
    set -l status_of_job 0
    while test -n "$spec"; and builtin jobs -q %$spec 2>/dev/null
        builtin wait %$spec 2>/dev/null
        set status_of_job $status
        builtin jobs -q %$spec 2>/dev/null
        or break
        # A stopped job has written its handle; drive that point and remove the file so the next
        # point writes a fresh one.
        set -l attempts 0
        set -l handle ''
        while test $attempts -lt 100
            if test -s $case_handle
                set handle (cat $case_handle)
                break
            end
            set attempts (math $attempts + 1)
            sleep 0.01
        end
        test -n "$handle"
        or break
        resume $handle >/dev/null 2>&1
        command rm -f $case_handle
        set points (math $points + 1)
        test $points -gt 20
        and break
    end
    set -l trace (string join '|' -- (cat $case_out))
    echo case $name trace=$trace points=$points status=$status_of_job
    test $points = $expected_points
end
