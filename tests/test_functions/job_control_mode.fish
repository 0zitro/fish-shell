# The job-control mode this shell is in.
#
# `status job-control` sets the mode; the mode is read through the `is-…-job-control` queries.
function job_control_mode
    for mode in no full interactive
        if status is-"$mode"-job-control
            echo -n -- "$mode";
            return 0
        end
    end
    return 1
end
