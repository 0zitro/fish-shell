# A function whose body suspends, loaded through `fish_function_path` by the test driver. The
# caller evaluates it inside a sourced file so the autoload and source frames have to be held by the
# calling task.
function autoload_suspension_case
    echo autoload_before
    set -l got (suspend >&3 2>/dev/null)
    echo "autoload_word=[$got]"
    echo autoload_after
end
