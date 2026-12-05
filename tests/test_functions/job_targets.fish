# The identities of the job whose spec is given: its task handles when it has a task stage,
# otherwise its process identifiers.
function job_targets
    set -l identities (jobs -i $argv[1])
    set -l handles (string match -r '^\^[0-9]+$' -- $identities)
    if set -q handles[1]
        printf '%s\n' $handles
    else
        printf '%s\n' $identities
    end
end
