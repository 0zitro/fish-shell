#!/usr/bin/env python3
import os
import signal
import tempfile

from pexpect_helper import SpawnedProc

sp = SpawnedProc(timeout=10)
send, sendline, sleep, expect_prompt, expect_re, expect_str = (
    sp.send,
    sp.sendline,
    sp.sleep,
    sp.expect_prompt,
    sp.expect_re,
    sp.expect_str,
)
expect_prompt()
handle_file = tempfile.mktemp()


def suspend_job(command):
    sendline(command)
    expect_prompt()
    # A wait without operands returns when the running task job reaches its suspension point, so
    # the handle file is written before the test reads it.
    sendline("wait")
    expect_prompt()


# fg accepts a suspension handle, resumes the job and waits for its completion.
suspend_job(f"begin; echo handle_first; suspend > {handle_file}; echo handle_second; end &")
sendline(f"set h (cat {handle_file}); fg $h")
expect_prompt("handle_second")
sendline("jobs")
expect_prompt("There are no jobs")

# bg accepts a suspension handle, resumes the job and returns without waiting.
suspend_job(f"begin; echo bg_first; suspend > {handle_file}; echo bg_second; end &")
sendline(f"set b (cat {handle_file}); bg $b; echo bg_status=[$status]")
expect_prompt("bg_status=\\[0\\]")
sendline("wait; jobs")
expect_prompt("There are no jobs")

# A second bg resumes the task to its next suspension point, which writes the next handle.
suspend_job(
    f"begin; echo cycle_one; suspend > {handle_file}; echo cycle_two; "
    f"suspend > {handle_file}; echo cycle_done; end &"
)
sendline(f"set c1 (cat {handle_file}); bg $c1; echo first_bg=[$status]")
expect_prompt("first_bg=\\[0\\]")
sendline("wait")
expect_prompt()
sendline(f"set c2 (cat {handle_file}); echo next_handle=[(string match -r '^\\^[0-9]+$' $c2)]; bg $c2")
expect_prompt("next_handle=\\[\\^[0-9]+\\]")
sendline("wait; jobs")
expect_prompt("There are no jobs")

# SIGINT to a foreground task job terminates it with the signal status and returns the prompt.
sendline("begin; sleep 5; end")
sleep(0.3)
send("\x03")
expect_prompt()
sendline("echo int_status=[$status]")
expect_prompt("int_status=\\[130\\]")

# A signal handler fires while a wait operation blocks the waiting task, and the task it is waiting
# for still completes.
sendline("function sig_cb --on-signal USR1; echo handler_seen; end")
expect_prompt()
sendline("begin; sleep 0.3; echo task_seen; end &")
expect_prompt()
sendline("wait")
sleep(0.1)
os.kill(sp.spawn.pid, signal.SIGUSR1)
expect_str("handler_seen")
expect_str("task_seen")
expect_prompt()
sendline("functions -e sig_cb; echo after_signals")
expect_prompt("after_signals")

# The prompt and the following command still work after the signal handling.
sendline("echo alive")
expect_prompt("alive")

# Diagnostic probe: no-operand foreground selection of two suspended task jobs.
foreground = SpawnedProc()
foreground.expect_prompt()
foreground.sendline("status job-control")
foreground.expect_prompt()
foreground.sendline(f"begin; echo A; suspend > {handle_file}; echo A_done; end &")
foreground.expect_prompt()
foreground.sendline("wait")
foreground.expect_prompt()
foreground.sendline(f"begin; echo B; suspend > {handle_file}; echo B_done; end &")
foreground.expect_prompt()
foreground.sendline("wait")
foreground.expect_prompt()
foreground.sendline(
    "echo states_before=[(jobs | string match -r 'running|suspended' | string join ,)]"
)
foreground.expect_prompt("states_before=\\[suspended,suspended\\]")
foreground.sendline("builtin fg")
foreground.expect_prompt("B_done")
foreground.sendline("echo fg_status=[$status]")
foreground.expect_prompt("fg_status=\\[0\\]")
foreground.sendline("echo after_count=(count (jobs | string replace -r '\\t.*' ''))")
foreground.expect_prompt("after_count=1")
foreground.sendline("builtin fg %1")
foreground.expect_prompt("A_done")
foreground.sendline("echo end_count=(count (jobs | string replace -r '\\t.*' ''))")
foreground.expect_prompt("end_count=0")

if os.path.exists(handle_file):
    os.unlink(handle_file)
