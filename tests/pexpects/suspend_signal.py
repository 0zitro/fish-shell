#!/usr/bin/env python3
from pexpect_helper import SpawnedProc

sp = SpawnedProc()
send, sendline, sleep, expect_prompt, expect_str = (
    sp.send,
    sp.sendline,
    sp.sleep,
    sp.expect_prompt,
    sp.expect_str,
)

expect_prompt()

# The command form of suspend starts its source as a task and returns the handle before the
# source reaches its blocking read, so Ctrl-C at the prompt does not interrupt the source.
sendline("set -l h (suspend 'read -l line')")
sleep(0.2)
send("\x03")
expect_prompt()
sendline("echo handle_count=(count $h)")
expect_str("handle_count=1")
expect_prompt()
