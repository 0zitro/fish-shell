# RUN: %fish %s

# A builtin before the last stage is a task.
printf 'builtin\n' | string replace builtin BUILTIN
# CHECK: BUILTIN

# A function before the last stage is a task.
function stage_function
    echo function-stage
end
stage_function | string replace function FUNCTION
# CHECK: FUNCTION-stage

# A block before the last stage is a task.
begin
    echo block-stage
end | string replace block BLOCK
# CHECK: BLOCK-stage

# The last builtin stage stays in the enclosing task.
printf 'last-builtin\n' | string replace last LAST
# CHECK: LAST-builtin

# The last function stage stays in the enclosing task and reads the pipe.
function stage_consume
    while read -l line
        echo consumed-$line
    end
end
printf 'one\n' | stage_consume
# CHECK: consumed-one

# The last block stage stays in the enclosing task.
printf 'two\n' | begin
    read -l line
    echo block-consumed-$line
end
# CHECK: block-consumed-two

# A definition made by the last stage is visible in the enclosing task.
printf '\n' | begin
    function pending_visible
        echo pending-visible
    end
end
pending_visible
# CHECK: pending-visible

# A definition made by a task stage does not reach the enclosing task.
begin
    function task_private
        echo task-private
    end
end | cat
type -q task_private
echo task_private_visible=$status
# CHECK: task_private_visible=1

# Every shell-evaluated stage of a background job is a task.
begin
    echo background-task
    function background_private
        echo background-private
    end
end &
wait
type -q background_private
echo background_private_visible=$status
# CHECK: background-task
# CHECK: background_private_visible=1
