# The identity of the job's first task stage, as a suspension handle.
function task_identity
    builtin jobs -i %$argv[1] | string match --regex '^\^[0-9]+$' | head -1
end
