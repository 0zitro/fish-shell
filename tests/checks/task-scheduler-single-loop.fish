# RUN: %fish %s

# A function stage launches a command substitution whose function autoloads a
# new definition while its own later pipeline stage is already runnable; that
# later stage must not run yet.
set -l reduction_dir (mktemp -d)
mkdir -p $reduction_dir/functions
printf 'echo autoload | /bin/cat >/dev/null\nfunction reduction_autoload\n    echo nested\nend\n' >$reduction_dir/functions/reduction_autoload.fish
set -g fish_function_path $reduction_dir/functions $fish_function_path
function reduction_producer
    set -l matched (reduction_autoload)
    printf '%s\n' $matched
end
reduction_producer | string replace nested NESTED | string replace NESTED matched
# CHECK: matched
rm -rf $reduction_dir

# fish_delta evaluates autoloaded functions and nested pipelines while its own
# output stages are runnable; the later stages consume the complete output.
touch $__fish_config_dir/functions/reduction-custom-function.fish
for path in fish_greeting fish_job_summary
    status get-file functions/$path.fish >$__fish_config_dir/functions/$path.fish
end
set -l greeting (sed 's/$/ # Modified/' $__fish_config_dir/functions/fish_greeting.fish)
string join -- \n $greeting >$__fish_config_dir/functions/fish_greeting.fish

fish_delta --no-diff --new |
    string match -r '.*\b(?:reduction-custom|fish_greeting|fish_job_summary)\b.*'
# CHECK: Changed: {{.*}}/fish/functions/fish_greeting.fish
# CHECK: Unmodified: {{.*}}/fish/functions/fish_job_summary.fish
# CHECK: New: {{.*}}/fish/functions/reduction-custom-function.fish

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
