# RUN: %fish %s

# A task's evaluation state is its frame stack, so an evaluation the `eval` builtin performs is part
# of that stack, and a suspension inside it must retain the same state as a suspension anywhere
# else. Each case below states that behaviour and is expected to fail while the evaluator does not
# retain an `eval`-evaluated suspension.
#
# A case is the function that performs the evaluation, its `drive_suspension_case` invocation, and
# the `# CHECK:` line stating the expected observation. A passing case is moved unchanged, with
# those lines letter-exact, to a behavioural check file — `drive_suspension_case` lives in
# `test_functions`, so the case works wherever it is placed. The `todo` status line and its check
# after each case exist only in this file: they state that the case is currently failing, so a case
# that starts passing fails here by that line while its expected-observation check starts matching.
# This file must hold only failing cases.

# A suspension at the top level of an `eval` source.
function case_eval
    eval 'suspend > $case_handle'
    echo after >>$case_out
end

drive_suspension_case eval case_eval 1
set -l eval_red (test $status = 0; and echo 0; or echo 1)
echo todo eval red=$eval_red
# CHECK: case eval trace=after points=1 status=0
# CHECK: todo eval red=1

# A suspension inside a block that the eval source opens.
function case_eval_block
    eval 'begin; echo before >> $case_out; suspend > $case_handle; echo after >> $case_out; end'
    echo tail >>$case_out
end

drive_suspension_case eval_block case_eval_block 1
set -l eval_block_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_block red=$eval_block_red
# CHECK: case eval_block trace=before|after|tail points=1 status=0
# CHECK: todo eval_block red=1

# A suspension at the top level of an eval source inside an `if`.
function case_eval_if
    if test -n x
        eval 'suspend > $case_handle'
        echo if-end >>$case_out
    end
end

drive_suspension_case eval_if case_eval_if 1
set -l eval_if_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_if red=$eval_if_red
# CHECK: case eval_if trace=if-end points=1 status=0
# CHECK: todo eval_if red=1

# A suspension at the top level of an eval source inside a loop, reached once per element.
function case_eval_for
    for value in a b
        eval "echo loop=\$value >> \$case_out; suspend > \$case_handle"
    end
    echo tail >>$case_out
end

drive_suspension_case eval_for case_eval_for 2
set -l eval_for_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_for red=$eval_for_red
# CHECK: case eval_for trace=loop=a|loop=b|tail points=2 status=0
# CHECK: todo eval_for red=1

# A suspension inside an eval source inside a function called twice.
function case_eval_function
    function todo_fragment
        eval 'suspend > $case_handle'
        echo fn-end >>$case_out
    end
    todo_fragment
    todo_fragment
end

drive_suspension_case eval_function case_eval_function 2
set -l eval_function_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_function red=$eval_function_red
# CHECK: case eval_function trace=fn-end|fn-end points=2 status=0
# CHECK: todo eval_function red=1

# A suspension inside an eval source that itself invokes eval.
function case_eval_nested
    eval 'eval "suspend > \$case_handle"; echo nested-end >> $case_out'
end

drive_suspension_case eval_nested case_eval_nested 1
set -l eval_nested_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_nested red=$eval_nested_red
# CHECK: case eval_nested trace=nested-end points=1 status=0
# CHECK: todo eval_nested red=1

# A suspension inside an eval source reached after the task was already resumed once.
function case_eval_after_resume
    echo before >>$case_out
    suspend >$case_handle
    eval 'echo resumed >> $case_out; suspend > $case_handle'
    echo after >>$case_out
end

drive_suspension_case eval_after_resume case_eval_after_resume 2
set -l eval_after_resume_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_after_resume red=$eval_after_resume_red
# CHECK: case eval_after_resume trace=before|resumed|after points=2 status=0
# CHECK: todo eval_after_resume red=1

# A suspension in an eval source joined from several arguments.
function case_eval_multiarg
    eval 'echo one' '>> $case_out; suspend > $case_handle'
end

drive_suspension_case eval_multiarg case_eval_multiarg 1
set -l eval_multiarg_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_multiarg red=$eval_multiarg_red
# CHECK: case eval_multiarg trace=one points=1 status=0
# CHECK: todo eval_multiarg red=1

# A suspension in an eval source evaluated during word expansion by a command substitution.
function case_eval_command_substitution
    set -l value (eval 'echo word; suspend > $case_handle')
    echo cmdsub=$value >>$case_out
end

drive_suspension_case eval_command_substitution case_eval_command_substitution 1
set -l eval_command_substitution_red (test $status = 0; and echo 0; or echo 1)
echo todo eval_command_substitution red=$eval_command_substitution_red
# CHECK: case eval_command_substitution trace=cmdsub=word points=1 status=0
# CHECK: todo eval_command_substitution red=1

set -l reds (math $eval_red + $eval_block_red + $eval_if_red + $eval_for_red + $eval_function_red + $eval_nested_red + $eval_after_resume_red + $eval_multiarg_red + $eval_command_substitution_red)
echo todos total=9 red=$reds
# CHECK: todos total=9 red=9
