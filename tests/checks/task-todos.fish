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

set -l reds (math $eval_command_substitution_red)
echo todos total=1 red=$reds
# CHECK: todos total=1 red=1
