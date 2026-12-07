#RUN: %fish %s

# Intentionally red ledger: these cases state the continuation contract for evaluations that are
# still entered through a native call. Each case asserts the intended retention: the task stops,
# writes a handle to its descriptor 3, and the driver resumes it with a word that the handler or
# sourced file observes. The cases fail until those entry points are framed. The handle and the
# trace travel over the job's pipe; no coordination file is used.

function todo_driver
    while read -l line
        if string match -qr '^\^[0-9]+$' -- $line
            resume $line continued
        else
            echo $line
        end
    end
end

# An `on-event` handler suspends the task that emitted the event and continues on resume.
function todo_event_handler --on-event todo-event
    echo event_before
    set -l got (suspend >&3 2>/dev/null)
    echo "event_word=[$got]"
    echo event_after
end
function todo_event_case
    emit todo-event
    echo event_task_after
end
todo_event_case 3>&1 | todo_driver
functions -e todo_event_handler
# CHECK: event_before
# CHECK: event_word=[continued]
# CHECK: event_after
# CHECK: event_task_after

# An `on-variable` handler suspends the task that set the variable.
function todo_variable_handler --on-variable todo_watched
    echo variable_before
    set -l got (suspend >&3 2>/dev/null)
    echo "variable_word=[$got]"
    echo variable_after
end
function todo_variable_case
    set -l todo_watched 1
    echo variable_task_after
end
todo_variable_case 3>&1 | todo_driver
functions -e todo_variable_handler
# CHECK: variable_before
# CHECK: variable_word=[continued]
# CHECK: variable_after
# CHECK: variable_task_after

# A `--no-scope-shadowing` handler receives the firing task's variable scope, and its suspension
# belongs to that task.
function todo_scope_handler --no-scope-shadowing --on-event todo-scope-event
    echo "scope=[$todo_scope_value]"
    set -l got (suspend >&3 2>/dev/null)
    echo "scope_word=[$got]"
end
function todo_scope_case
    set -l todo_scope_value firing_scope
    emit todo-scope-event
    echo scope_task_after
end
todo_scope_case 3>&1 | todo_driver
functions -e todo_scope_handler
# CHECK: scope=[firing_scope]
# CHECK: scope_word=[continued]
# CHECK: scope_task_after

# A process-exit handler for the task's child suspends the task that owns the wait.
function todo_process_case
    command sleep 0.05 &
    set -l child $last_pid
    function todo_process_handler --on-process-exit $child
        echo process_before
        set -l got (suspend >&3 2>/dev/null)
        echo "process_word=[$got]"
        echo process_after
    end
    command sleep 0.1
    echo process_task_after
end
todo_process_case 3>&1 | todo_driver
functions -e todo_process_handler
# CHECK: process_before
# CHECK: process_word=[continued]
# CHECK: process_after
# CHECK: process_task_after

# `source` in a task retains the file's frames at a suspension. The source text comes from a pipe.
function todo_source_case
    echo -- 'echo source_before
set -l got (suspend >&3 2>/dev/null)
echo "source_word=[$got]"
echo source_after' | source
    echo source_task_after
end
todo_source_case 3>&1 | todo_driver
# CHECK: source_before
# CHECK: source_word=[continued]
# CHECK: source_after
# CHECK: source_task_after

# An autoload reached from the sourced text retains the source and autoload frames. The function is
# loaded from the test driver's autoload directory.
function todo_autoload_case
    echo -- 'autoload_suspension_case
echo autoload_entry_after' | source
    echo autoload_task_after
end
todo_autoload_case 3>&1 | todo_driver
# CHECK: autoload_before
# CHECK: autoload_word=[continued]
# CHECK: autoload_after
# CHECK: autoload_entry_after
# CHECK: autoload_task_after
