# The job spec of the most recently started group root.
#
# A child job started by a task shares its group's id and has no job spec of its own, so the
# listing's non-root rows are skipped.
function task_job_spec
    set -l lines (builtin jobs)
    set -l roots (string match -r '^[0-9]+\t.*' -- $lines)
    string replace -r '^([0-9]+)\t.*' '$1' -- $roots[1]
end
