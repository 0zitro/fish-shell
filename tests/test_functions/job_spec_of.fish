# The job spec of the group root whose command line contains the given text.
#
# Only group roots carry a job spec; a child job started by a task shares its group's id and is
# reached through its stages or process identifier.
function job_spec_of
    set -l lines (builtin jobs)
    set -l matching (string match -r -- '^[0-9]+\t.*'$argv[1] $lines)
    string replace -r '^([0-9]+)\t.*' '$1' -- $matching[1]
end
