# RUN: %fish %s

# A block stage expands a command substitution whose command autoloads a function;
# its own later stages must not run before that expansion returns.
begin
    set -l matched (printf 'grep\n' | grep grep)
    printf '%s\n' $matched
end | string replace grep GREP | string replace GREP matched
# CHECK: matched

# A builtin stage reading a large stream suspends at its descriptor and resumes only
# as the earlier stages produce bytes; the later stages consume its output.
begin
    for i in (seq 1 4096)
        echo line$i
    end
end | string replace line L | string replace L X | count
# CHECK: 4096

# Source reads its stdin through the descriptor wait before evaluating the script.
string join \n 'echo sourced-one' 'echo sourced-two' | source
# CHECK: sourced-one
# CHECK: sourced-two

# A foreground pipeline blocks the session task until every stage finishes.
begin
    echo alpha
    echo beta
end | string replace alpha A | string replace beta B
# CHECK: A
# CHECK: B
