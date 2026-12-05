# Wait until a job reports a suspended state.
#
# With a job spec, that job is observed; without one, any job in the listing is. The diagnostic on
# timeout distinguishes a job that never suspended from a test that polled the wrong job.
function wait_suspended
    for attempt in (seq 200)
        if set -q argv[1]
            builtin jobs %$argv[1] 2>/dev/null | string match -q '*suspended*'
        else
            builtin jobs | string match -q '*suspended*'
        end
        and return 0
        sleep 0.01
    end
    echo "wait_suspended: $(builtin jobs | string join '; ')" >&2
    return 1
end
